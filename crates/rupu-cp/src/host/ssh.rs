//! SSH transport: dispatch/observe/control runs on a host reachable over `ssh`.
//!
//! Auth is delegated entirely to the system `ssh` (ssh-agent / `~/.ssh/config`
//! / default keys); rupu stores no key material. Every remote argument is
//! shell-escaped before being joined into the remote command, because `ssh`
//! re-parses remote args through the remote login shell.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::stream::Stream;
use futures_util::StreamExt as _;
use rupu_orchestrator::runs::RunStore;
use rupu_runtime::argv::{FeatureSet, LaunchMessaging, RunArgv, WorkflowControl};
use rupu_runtime::services::operator::{
    MessageErrorReply, MessagesView, OperatorSendReply, ViewQuery,
};
use rupu_skills::ship::{encode_stream, PackedSkill};
use ulid::Ulid;

use crate::{
    agent_launcher::AgentLaunchRequest,
    host::connector::{
        blocking_host, mirror_stream_run_events, read_transcript_file, CoverageRead,
        EventByteStream, FeedGuard, HostCapabilities, HostConnector, HostConnectorError, HostInfo,
        NetflowLanding, OperatorMessageRequest, RunKind, RunListQuery, RunStartEvidence,
        MAX_WORKSPACE_BYTES,
    },
    host::skill_ship::{
        prefixed, ref_arg, ship_through, ShipMemo, ShipOutcome, SkillBundle, Transfer,
    },
    launcher::LaunchRequest,
    node::{
        protocol::{
            ArtifactFile, RunSpec, RunSpecKind, CAP_AGENT_MESSAGING_TOOLS, CAP_AGENT_NO_MESSAGING,
            CAP_AGENT_SKILLS, CAP_AGENT_SKILL_BUNDLE, CAP_RUN_CODENAME_FLAG, CAP_RUN_LIST,
            CAP_RUN_MESSAGES, CAP_WORKFLOW_RESUME_IF_UNFINISHED, FEATURES_SUBCOMMAND,
        },
        NodeMirror,
    },
    session_sender::SendMessageRequest,
    session_starter::SessionStartRequest,
};

// ── Pure builder functions ────────────────────────────────────────────────────

pub(crate) use rupu_runtime::argv::shell_escape;

/// Join an argv into a single shell command string with each token escaped.
pub(crate) fn build_remote_command(argv: &[String]) -> String {
    argv.iter()
        .map(|a| shell_escape(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `rupu workflow resume` [`SshHostConnector::resume_run`] sends.
/// `if_unfinished` adds `--if-unfinished`, which only a remote advertising
/// [`CAP_WORKFLOW_RESUME_IF_UNFINISHED`] accepts. Public so `rupu-cli` can
/// check its own clap accepts exactly this argv.
#[doc(hidden)]
pub fn resume_argv(run_id: &str, if_unfinished: bool) -> RunArgv {
    RunArgv::WorkflowControl(WorkflowControl::Resume {
        run_id: run_id.to_string(),
        mode: None,
        if_unfinished,
        restart_interrupted: false,
    })
}

/// Printed by a launch ([`SshHostConnector::detach_launch_argv`]) whose
/// remote predates `--codename`, so the codename went as `RUPU_CODENAME`.
const LAUNCH_CODENAME_ENV: &str = "rupu-launch: codename-env";

/// Printed, instead of launching, by the skills launch gate
/// ([`LAUNCH_GATES`]) when the remote `rupu __features` doesn't list
/// [`CAP_AGENT_SKILLS`]: its `rupu run` would reject `--skill` and the
/// detached unit would die without a trace.
const LAUNCH_SKILLS_UNSUPPORTED: &str = "rupu-launch: skills-unsupported";

/// Printed, instead of launching, by the no-messaging launch gate
/// ([`LAUNCH_GATES`]) when the remote `rupu __features` doesn't list
/// [`CAP_AGENT_NO_MESSAGING`]: its `rupu run` would reject `--no-messaging`.
const LAUNCH_NO_MESSAGING_UNSUPPORTED: &str = "rupu-launch: no-messaging-unsupported";

/// Printed, instead of launching, by the messaging-tools launch gate
/// ([`LAUNCH_GATES`]) when the remote `rupu __features` doesn't list
/// [`CAP_AGENT_MESSAGING_TOOLS`]: its `rupu run` would reject
/// `--messaging-tool`.
const LAUNCH_MESSAGING_TOOLS_UNSUPPORTED: &str = "rupu-launch: messaging-tools-unsupported";

/// Printed, instead of launching, by a launch gate
/// when `rupu` is not on the remote's non-interactive PATH, so the refusal
/// names the missing binary rather than an old one.
const LAUNCH_RUPU_NOT_FOUND: &str = "rupu-launch: rupu-not-found";

/// Printed, instead of answering, by the skill-bundle gate
/// ([`SshHostConnector::skills_bundle_gate`], and the bundle's launch gate)
/// when the remote `rupu __features` doesn't list
/// [`CAP_AGENT_SKILL_BUNDLE`]: it can't cache shipped skills, so the unit
/// runs with that host's installed ones.
const SKILLS_BUNDLE_UNSUPPORTED: &str = "rupu-skills: bundle-unsupported";

/// A feature an agent launch needs from the remote's `rupu`, checked by the
/// remote itself in the launch command ([`feature_gate`]): a remote whose
/// `rupu __features` doesn't list `feature` prints `marker` and launches
/// nothing. Each changes what the run does, so there is no downgraded form
/// to run instead.
struct LaunchGate {
    feature: &'static str,
    marker: &'static str,
    /// The launch carries what needs `feature`.
    needs: fn(&rupu_runtime::argv::AgentRun) -> bool,
    /// Also sent as its own command before the mirror run exists
    /// ([`SshHostConnector::launch_gate_command`]), so a refused unit leaves
    /// no run behind. Not for the bundle: a dispatched unit's ship already
    /// asked.
    precheck: bool,
    /// The refusal, after "host <id> runs a rupu without ".
    refusal: &'static str,
}

/// Every launch gate, in the order a remote checks them.
const LAUNCH_GATES: [LaunchGate; 4] = [
    LaunchGate {
        feature: CAP_AGENT_SKILLS,
        marker: LAUNCH_SKILLS_UNSUPPORTED,
        needs: |a| !a.skills.is_empty() || !a.preload_skills.is_empty(),
        precheck: true,
        refusal: "workflow-step skills support, so this unit's skills cannot be delivered",
    },
    LaunchGate {
        feature: CAP_AGENT_SKILL_BUNDLE,
        marker: SKILLS_BUNDLE_UNSUPPORTED,
        needs: |a| a.skill_bundle.is_some(),
        precheck: false,
        refusal: "shipped-skills support (no agent.skill_bundle), so this unit's shipped \
                  skills cannot be delivered",
    },
    LaunchGate {
        feature: CAP_AGENT_NO_MESSAGING,
        marker: LAUNCH_NO_MESSAGING_UNSUPPORTED,
        needs: |a| a.messaging == LaunchMessaging::Off,
        precheck: true,
        refusal: "--no-messaging support (no agent.no_messaging), so this unit cannot run \
                  with its messaging off",
    },
    LaunchGate {
        feature: CAP_AGENT_MESSAGING_TOOLS,
        marker: LAUNCH_MESSAGING_TOOLS_UNSUPPORTED,
        needs: |a| matches!(a.messaging, LaunchMessaging::Tools(_)),
        precheck: true,
        refusal: "--messaging-tool support (no agent.messaging_tools), so this unit cannot \
                  run with only its workflow's messaging tools",
    },
];

/// The gates `argv` needs; none for anything but an agent launch.
fn launch_gates(argv: &RunArgv) -> impl Iterator<Item = &'static LaunchGate> + '_ {
    LAUNCH_GATES.iter().filter(move |g| match argv {
        RunArgv::Agent(a) => (g.needs)(a),
        _ => false,
    })
}

/// Captures the remote `rupu __features` report into `$f`, once per command.
fn features_capture() -> String {
    let probe = build_remote_command(&["rupu".to_string(), FEATURES_SUBCOMMAND.to_string()]);
    format!("f=$({probe} 2>/dev/null)")
}

/// A shell test: the report in `$f` ([`features_capture`]) lists `feature`.
fn features_list(feature: &str) -> String {
    format!(
        "printf '%s\\n' \"$f\" | grep -qF {}",
        shell_escape(&format!("\"{feature}\""))
    )
}

/// Runs `then` only when the remote's `rupu __features` lists every
/// `(feature, marker)` feature, else prints the first missing one's marker;
/// prints [`LAUNCH_RUPU_NOT_FOUND`] when the remote has no `rupu` on its
/// non-interactive PATH. The report is captured once.
fn feature_gate(checks: &[(&str, &str)], then: &str) -> String {
    let gated = checks
        .iter()
        .rev()
        .fold(then.to_string(), |inner, (feature, marker)| {
            format!(
                "if {}; then {inner}; else echo {}; fi",
                features_list(feature),
                shell_escape(marker)
            )
        });
    format!(
        "if ! command -v rupu >/dev/null 2>&1; then echo {}; else {}; {gated}; fi",
        shell_escape(LAUNCH_RUPU_NOT_FOUND),
        features_capture(),
    )
}

/// Whether `stdout` has `marker` on a line of its own.
fn printed(stdout: &str, marker: &str) -> bool {
    stdout.lines().any(|l| l.trim() == marker)
}

/// Printed, instead of running `rupu __message`, by [`message_command`]'s
/// gate when the remote `rupu __features` doesn't list [`CAP_RUN_MESSAGES`].
const MESSAGES_UNSUPPORTED: &str = "rupu-message: unsupported";

/// The one remote command an SSH messages call sends: `rupu <argv>`
/// ([`message_list_argv`] / [`message_send_argv`]) behind [`feature_gate`]
/// on [`CAP_RUN_MESSAGES`] and, for guarded sends, `run.messages.expected_run`
/// — the remote decides in the same session, so a
/// call costs it no extra connection. Every word is quoted on its own; a
/// value rides as one `--flag=value` word, so a body with quotes, newlines or
/// a leading `-` arrives intact.
fn message_command(argv: &[String], expected_run: bool) -> String {
    let cmd: Vec<String> = std::iter::once("rupu".to_string())
        .chain(argv.iter().cloned())
        .collect();
    let mut gates = vec![(CAP_RUN_MESSAGES, MESSAGES_UNSUPPORTED)];
    if expected_run {
        gates.push((
            crate::node::protocol::CAP_RUN_MESSAGES_EXPECTED_RUN,
            MESSAGES_UNSUPPORTED,
        ));
    }
    feature_gate(&gates, &build_remote_command(&cmd))
}

/// Printed, instead of running `rupu __board`, by [`board_command`]'s gate
/// when the remote `rupu __features` doesn't list
/// [`crate::node::protocol::CAP_RUN_BOARD`].
const BOARD_UNSUPPORTED: &str = "rupu-board: unsupported";

/// The one remote command an SSH board read sends: `rupu __board <id>`
/// ([`board_argv`]) behind [`feature_gate`] on `run.board`, as
/// [`message_command`] gates `__message`.
fn board_command(id: &str) -> String {
    let cmd: Vec<String> = std::iter::once("rupu".to_string())
        .chain(board_argv(id))
        .collect();
    feature_gate(
        &[(crate::node::protocol::CAP_RUN_BOARD, BOARD_UNSUPPORTED)],
        &build_remote_command(&cmd),
    )
}

/// The argv (after `rupu`) of the `rupu __board` that reads run `id`'s
/// board. Public so `rupu-cli` can check its own clap accepts it.
#[doc(hidden)]
pub fn board_argv(id: &str) -> Vec<String> {
    vec!["__board".to_string(), id.to_string()]
}

/// The argv (after `rupu`) of the `rupu __message list` that reads `q` of
/// `id`'s messages. Public so `rupu-cli` can check its own clap accepts it.
#[doc(hidden)]
pub fn message_list_argv(id: &str, q: &ViewQuery) -> Vec<String> {
    let mut argv = vec!["__message".to_string(), "list".to_string(), id.to_string()];
    if let Some(after) = &q.after {
        argv.push(format!("--after={after}"));
    }
    if q.limit != usize::MAX {
        argv.push(format!("--limit={}", q.limit));
    }
    if let Some(kinds) = &q.kinds {
        let kinds: Vec<&str> = kinds.iter().map(|k| k.as_str()).collect();
        argv.push(format!("--kind={}", kinds.join(",")));
    }
    argv
}

/// The argv (after `rupu`) of the `rupu __message send` that sends `msg`
/// into `id`'s space. Public so `rupu-cli` can check its own clap accepts it.
#[doc(hidden)]
pub fn message_send_argv(id: &str, msg: &OperatorMessageRequest) -> Vec<String> {
    let mut argv = vec![
        "__message".to_string(),
        "send".to_string(),
        id.to_string(),
        format!("--body={}", msg.body),
    ];
    if let Some(to) = &msg.to {
        argv.push(format!("--to={to}"));
    }
    if let Some(expected_run_id) = &msg.expected_run_id {
        argv.push(format!("--expected-run-id={expected_run_id}"));
    }
    if msg.urgent {
        argv.push("--urgent".to_string());
    }
    if let Some(viewer) = &msg.viewer {
        argv.push(format!("--viewer={viewer}"));
    }
    argv
}

/// Printed by [`resume_command`] when it dispatched `--if-unfinished`.
const RESUME_GUARDED: &str = "rupu-resume: if-unfinished";
/// Printed by [`resume_command`] when it dispatched the bare resume.
const RESUME_BARE: &str = "rupu-resume: bare";

/// The one remote command [`SshHostConnector::resume_run`] sends: ask the
/// remote `rupu` for its features, then dispatch the detached resume —
/// with `--if-unfinished` when the report lists
/// [`CAP_WORKFLOW_RESUME_IF_UNFINISHED`], bare otherwise — and print which
/// one ([`RESUME_GUARDED`] / [`RESUME_BARE`]):
///
/// ```text
/// if 'rupu' '__features' 2>/dev/null | grep -qF '"workflow.resume_if_unfinished"'; then
///   echo '<guarded>'; <detached resume --if-unfinished>;
/// else
///   echo '<bare>'; <detached resume>;
/// fi
/// ```
///
/// - **One session.** The variant is chosen by the binary that then runs
///   it, and a resume costs the host no extra ssh connection.
/// - **The bare branch is the fallback.** A remote predating `__features`
///   (clap: unrecognized subcommand), one with no `rupu` on its PATH, and
///   one whose report doesn't list the feature all take it: their clap
///   would reject the flag, and the detached resume would fail without a
///   trace.
/// - **The report is matched as the quoted JSON string**, which only an
///   element of its `features` array can contain.
///
/// Both branches end in a backgrounding detach, so only an ssh failure
/// makes the command fail.
fn resume_command(run_id: &str) -> String {
    let probe = build_remote_command(&["rupu".to_string(), FEATURES_SUBCOMMAND.to_string()]);
    let feature = shell_escape(&format!("\"{CAP_WORKFLOW_RESUME_IF_UNFINISHED}\""));
    let resume = |if_unfinished| {
        SshHostConnector::detach(&resume_argv(run_id, if_unfinished).to_shell("rupu"))
    };
    format!(
        "if {probe} 2>/dev/null | grep -qF {feature}; then echo {}; {}; else echo {}; {}; fi",
        shell_escape(RESUME_GUARDED),
        resume(true),
        shell_escape(RESUME_BARE),
        resume(false),
    )
}

/// The `rupu run list` argv (after `rupu`) every SSH run listing sends —
/// `list_runs` and `dashboard_summary` share one cached listing.
const RUN_LIST_ARGV: [&str; 6] = ["--format", "json", "run", "list", "--limit", "10000"];

/// Printed on stderr by [`run_list_command`] when the listing failed on a
/// remote whose `rupu __features` lists [`CAP_RUN_LIST`].
const RUN_LIST_SUPPORTED: &str = "rupu-run-list: supported";

/// The one remote command an SSH run listing sends: `rupu run list`, and —
/// only when that FAILS — the remote's own `rupu __features`, printing
/// [`RUN_LIST_SUPPORTED`] on stderr when it lists [`CAP_RUN_LIST`]; the
/// listing's exit status is kept:
///
/// ```text
/// <rupu run list>; rc=$?;
/// if [ "$rc" -ne 0 ] && 'rupu' '__features' 2>/dev/null | grep -qF '"run.list"'; then
///   echo '<supported>' >&2;
/// fi; exit "$rc"
/// ```
///
/// One ssh session either way (the feature check is a capability gate, not
/// an extra probe per listing), and a successful listing never runs it.
/// [`run_list_failure`] reads the marker to tell a remote that has `run
/// list` but failed from one that predates it.
fn run_list_command() -> String {
    let list: Vec<String> = std::iter::once("rupu")
        .chain(RUN_LIST_ARGV)
        .map(str::to_string)
        .collect();
    let probe = build_remote_command(&["rupu".to_string(), FEATURES_SUBCOMMAND.to_string()]);
    format!(
        "{}; rc=$?; if [ \"$rc\" -ne 0 ] && {probe} 2>/dev/null | grep -qF {}; then echo {} >&2; fi; exit \"$rc\"",
        build_remote_command(&list),
        shell_escape(&format!("\"{CAP_RUN_LIST}\"")),
        shell_escape(RUN_LIST_SUPPORTED),
    )
}

/// Whether `id` is shaped like a locally-minted rupu run id (`run_<ULID>`):
/// non-empty and `[A-Za-z0-9_]` only.
///
/// Every remote command that interpolates a run id UNQUOTED into a
/// `$HOME/.rupu/...` path — the tail pump's `tail -F` / `cat` commands, the
/// launch wrapper's stderr redirect, `launch_diagnostics`' `cat` — depends on
/// this alphabet: it contains no shell metacharacters, so the concatenation
/// cannot be broken out of, and the paths can't be single-quoted because
/// `$HOME` has to expand on the remote shell. Ids minted here satisfy it by
/// construction; ids that arrive from outside (the CP HTTP API, a dispatcher
/// poll) MUST be checked with this before any such interpolation.
pub(crate) fn is_safe_run_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The run directory a launched run will populate on the executing host.
/// Unquoted `$HOME`: must expand remotely. Callers guarantee
/// [`is_safe_run_id`].
fn remote_run_dir(run_id: &str) -> String {
    format!("$HOME/.rupu/runs/{run_id}")
}

/// Where a detached launch's stderr is captured on the executing host —
/// `$HOME/.rupu/runs/<run_id>/launch.log`, INSIDE the run directory so it
/// shares the run's lifecycle: `rupu run delete` / `RunStore::delete` remove
/// the whole directory, so the logs never accumulate outside their runs.
/// Callers guarantee [`is_safe_run_id`].
fn remote_launch_log(run_id: &str) -> String {
    format!("{}/launch.log", remote_run_dir(run_id))
}

/// Build the branch that backgrounds `remote_cmd`, detached from the SSH
/// session, via `setsid` when the remote shell has it or `nohup` otherwise.
///
/// `setsid` is not installed on macOS, so a fleet host running macOS killed
/// every detached launch instantly with `command not found: setsid` — the
/// Linux fleet never noticed because `setsid` ships there by default. The
/// surrounding subshell (in [`SshHostConnector::detach_launch`]) plus `&`
/// already double-forks, and stdin/stdout are already redirected, so `nohup`
/// is sufficient for the process to survive the ssh session closing; the
/// existing `>/dev/null` redirects mean it never gets the chance to write a
/// `nohup.out`.
///
/// `stderr_redirect` is the trailing redirect (e.g. `2>&1` or `2>>{log}`),
/// shared verbatim between both branches so the two callers
/// ([`SshHostConnector::detach`] and [`SshHostConnector::detach_launch`])
/// cannot drift on it. The returned fragment is NOT parenthesised — callers
/// that need the whole thing backgrounded as one unit wrap it themselves.
fn detach_fragment(remote_cmd: &str, stderr_redirect: &str) -> String {
    format!(
        "if command -v setsid >/dev/null 2>&1; then setsid {remote_cmd} </dev/null >/dev/null {stderr_redirect} & else nohup {remote_cmd} </dev/null >/dev/null {stderr_redirect} & fi"
    )
}

/// Token the run-start evidence probe prints when the host DOES show the run
/// started, and the one it prints when it does not. The probe always exits 0
/// and answers on stdout so a transport failure (ssh exit 255, no output) is
/// distinguishable from a real "no trace" answer — testing the exit code
/// alone conflates the two, and blaming a launch because the network blinked
/// is exactly the false positive this whole probe exists to remove.
pub(crate) const RUN_START_EVIDENCE_YES: &str = "rupu_run_started";
pub(crate) const RUN_START_EVIDENCE_NO: &str = "rupu_run_no_trace";

/// The remote shell command that answers "did this run's process actually
/// start on this host?".
///
/// Four independent pieces of evidence, OR-ed, cheapest first:
///
/// 1. **A non-empty transcript.** `run_agent` opens
///    `$HOME/.rupu/transcripts/<run_id>.jsonl` and writes `RunStart` into it
///    as its very first act, so this is true within seconds of the remote
///    `rupu` starting — and stays true. This is the signal that makes the
///    probe useful at all: `run.json`, the thing `get_run` reads, is not
///    written until the agent FINISHES.
/// 2. **A non-empty `run.json` / `events.jsonl` / `step_results.jsonl`** in
///    the run directory — a workflow run's equivalent early artifacts.
/// 3. **A live process carrying this run's id.** Both launch argv builders
///    pass `--run-id <run_id>`, so this answers the question directly and
///    without depending on where the remote `rupu` decided to put its
///    transcript (a staged workspace containing its own `.rupu/` moves it).
///
/// Deliberately NOT evidence: the run DIRECTORY, and `launch.log`. The
/// detached launch wrapper (`detach_launch`) creates both itself, BEFORE the
/// remote `rupu` runs — they exist just as much for a launch that died
/// instantly, so keying on them would make the probe answer "started" for
/// exactly the failure it must still catch. The run's `coverage.jsonl` is in
/// the same class: `rupu run` writes its begin line before the provider
/// pre-flight, so it survives a launch that died on missing credentials (the
/// pump likewise does not count its `tail` header as a sign of life).
///
/// The `pgrep` pattern is written `[-]-run-id` on purpose: the shell running
/// this command has the pattern in its OWN `/proc/<pid>/cmdline`, and a
/// literal `--run-id <id>` there would make the probe match itself and report
/// every dead run as alive. The character class breaks the literal match
/// while matching the same target text — the classic `grep [p]attern` guard.
///
/// `$HOME` is interpolated unquoted so it expands on the remote shell, which
/// is why `run_id` must satisfy [`is_safe_run_id`] — callers check it.
pub(crate) fn remote_start_evidence_cmd(run_id: &str) -> String {
    let dir = remote_run_dir(run_id);
    format!(
        "if [ -s $HOME/.rupu/transcripts/{run_id}.jsonl ] \
|| [ -s {dir}/run.json ] || [ -s {dir}/events.jsonl ] \
|| [ -s {dir}/step_results.jsonl ] \
|| pgrep -f -- '[-]-run-id {run_id}' >/dev/null 2>&1; \
then echo {RUN_START_EVIDENCE_YES}; else echo {RUN_START_EVIDENCE_NO}; fi"
    )
}

/// Run [`remote_start_evidence_cmd`] and classify the answer.
///
/// Shared by [`HostConnector::run_start_evidence`] and the tail pump so the
/// coordinator's poll loop and the mirror can never disagree about whether a
/// run started. Anything that is not one of the two expected tokens — a
/// failed ssh, an empty answer, a host whose shell printed something else —
/// is [`RunStartEvidence::Unknown`], never `NoTrace`.
pub(crate) async fn probe_run_start_evidence(
    exec: &dyn RemoteExec,
    run_id: &str,
) -> RunStartEvidence {
    if !is_safe_run_id(run_id) {
        return RunStartEvidence::Unknown;
    }
    let Ok(out) = exec.run(&remote_start_evidence_cmd(run_id)).await else {
        return RunStartEvidence::Unknown;
    };
    match out.stdout.trim() {
        RUN_START_EVIDENCE_YES => RunStartEvidence::Started,
        RUN_START_EVIDENCE_NO => RunStartEvidence::NoTrace,
        _ => RunStartEvidence::Unknown,
    }
}

/// Upper bound on the launch-log excerpt `launch_diagnostics` returns. The
/// log is the process's whole stderr; the diagnosis of a dead launch is in
/// its last lines (the `Error: …` a failing `rupu run` prints on exit), so
/// the excerpt keeps the TAIL.
pub(crate) const LAUNCH_DIAGNOSTICS_MAX_CHARS: usize = 4096;

/// The last `max_chars` chars of `s` (on a char boundary), prefixed with an
/// ellipsis when anything was cut.
pub(crate) fn tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    let skip = total - max_chars;
    let start = s
        .char_indices()
        .nth(skip)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    format!("…{}", &s[start..])
}

/// Boundary check on the working dir `rupu __workspace stage` printed.
///
/// The value is REMOTE OUTPUT — a line of stdout from the executing host —
/// and it goes on to be interpolated into three more remote commands (the
/// launch's `cd`, `__workspace collect`, `__workspace discard`). Each of
/// those shell-escapes it, so this is defence in depth rather than the only
/// line: a legitimate stage prints exactly one absolute path, and anything
/// else (an embedded newline, a control character, a relative path) means a
/// garbled transport or a host that is not running the helper it claims to,
/// and is refused HERE so the value never reaches a point of use at all.
fn validate_staged_working_dir(dir: &str) -> Result<(), HostConnectorError> {
    if !dir.starts_with('/') {
        return Err(HostConnectorError::Invalid(format!(
            "remote stage returned a non-absolute working dir: {dir:?}"
        )));
    }
    if dir.chars().any(char::is_control) {
        return Err(HostConnectorError::Invalid(format!(
            "remote stage returned a working dir containing control characters: {dir:?}"
        )));
    }
    Ok(())
}

/// Connect timeout (seconds) for the short request/response ssh calls —
/// `RemoteExec::run` and `RemoteExec::run_bytes`, which back
/// `remote_json_rows` / `remote_json_item` / `remote_workflow` / `info` /
/// `dashboard_summary`. Bounds a dead host to ~3s instead of stalling the
/// dashboard fan-out — the SSH analogue of the HTTP connector's 5s/30s bound.
pub(crate) const SHORT_CALL_CONNECT_TIMEOUT_SECS: u32 = 3;

/// How long a streamed ssh artifact pull may go without receiving a byte
/// before it is abandoned. A connected-but-silent host would otherwise hold
/// the coordinator's shared pull (and everyone waiting on it) forever.
pub(crate) const SSH_PULL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Connect timeout (seconds) for the launch-path pump's long-lived `tail -F`
/// ssh (`RemoteExec::spawn_lines`, used only by `spawn_tail_pump`). That is a
/// streaming connection meant to stay open for the run's duration, not a
/// probe — it keeps the original, more generous bound rather than the
/// tightened short-call one.
pub(crate) const PUMP_CONNECT_TIMEOUT_SECS: u32 = 10;

/// Build the args (after the `ssh` program) to run `remote_command` on `host`.
///
/// Flags emitted:
/// - `-o BatchMode=yes`  — fail fast on missing key rather than prompting
/// - `-o ConnectTimeout=<connect_timeout_secs>` — don't hang indefinitely on
///   unreachable hosts. Callers pass [`SHORT_CALL_CONNECT_TIMEOUT_SECS`] for
///   one-shot request/response calls and [`PUMP_CONNECT_TIMEOUT_SECS`] for the
///   long-lived tail pump — see those constants' docs.
/// - `-i <identity_file>` — if provided
/// - `-p <port>` — if provided
/// - `<host>` — always present
/// - `<remote_command>` — always last
pub(crate) fn ssh_argv(
    host: &str,
    port: Option<u16>,
    identity_file: Option<&Path>,
    remote_command: &str,
    connect_timeout_secs: u32,
) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={connect_timeout_secs}"),
    ];
    if let Some(id) = identity_file {
        argv.push("-i".to_string());
        argv.push(id.to_string_lossy().into_owned());
    }
    if let Some(p) = port {
        argv.push("-p".to_string());
        argv.push(p.to_string());
    }
    argv.push(host.to_string());
    argv.push(remote_command.to_string());
    argv
}

/// If `line` is a `tail` file-header (`==> <path> <==`), return the path.
pub(crate) fn parse_tail_marker(line: &str) -> Option<&str> {
    let t = line.trim();
    let inner = t.strip_prefix("==> ")?.strip_suffix(" <==")?;
    if inner.is_empty() {
        None
    } else {
        Some(inner)
    }
}

/// Sentinel the remote prints instead of a body when the file is absent, so
/// "no such file" (a complete, empty answer once the run is terminal) is
/// distinguishable from "ssh never reached the host" (no stdout at all).
pub(crate) const NO_FILE_SENTINEL: &str = "__RUPU_NO_FILE__";

/// One-shot read of a remote transcript. Single-quoted path; stderr dropped.
pub(crate) fn single_cat_command(remote: &str) -> String {
    format!(
        "cat {} 2>/dev/null || printf '{NO_FILE_SENTINEL}\\n'",
        shell_escape(remote)
    )
}

fn cache_io_err(e: std::io::Error) -> HostConnectorError {
    HostConnectorError::Invalid(format!("transcript cache io: {e}"))
}

/// Write `body` to `cache` atomically (tmp + rename), then the `.complete`
/// sidecar when `complete` (spec §6.1 step 4).
///
/// One hop to tokio's blocking pool for the whole sequence, so the mark is
/// only ever written right after its own rename, and a caller dropped
/// mid-await still leaves the write to run to completion.
///
/// The tmp name carries a fresh ULID. A fixed `{cache}.tmp` is shared by every
/// concurrent pull of the same path — and pulls are PER REQUEST, so two
/// viewers opening the same transcript are enough: both `write` the same tmp
/// (truncating each other), and the spliced result gets renamed in — marked
/// `.complete`, and so authoritative forever, when the pull was terminal.
///
/// The rename also means this must be the file's ONLY writer: a lazy tail
/// feeding `cache` is retired (`LazyTailRegistry::retire`) before the
/// authoritative pull calls this, so the sidecar is only ever written over an
/// atomically-replaced file. See `pump_pull_step_transcripts`.
pub(crate) async fn write_cache_file(
    cache: PathBuf,
    body: String,
    complete: bool,
) -> Result<(), HostConnectorError> {
    blocking_host(move || write_cache_file_blocking(&cache, &body, complete)).await
}

fn write_cache_file_blocking(
    cache: &Path,
    body: &str,
    complete: bool,
) -> Result<(), HostConnectorError> {
    let io = cache_io_err;
    if let Some(dir) = cache.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", cache.display(), Ulid::new()));
    std::fs::write(&tmp, body).map_err(io)?;
    std::fs::rename(&tmp, cache).map_err(io)?;
    if complete {
        std::fs::write(crate::host::transcript_paths::complete_marker(cache), b"").map_err(io)?;
    }
    Ok(())
}

// ── Remote-CLI → CP wire-row reshaping ─────────────────────────────────────────
//
// SSH hosts can't serve the CP HTTP API, so list views are sourced by shelling
// `rupu` over ssh and reshaping the CLI's report rows into the CP wire shapes
// the web UI expects. The mappings are lossy where the CLI omits a field
// (per-run cost/turns/duration, cycle ran/skipped/failed counts) — those render
// blank rather than wrong.

/// A zero `UsageSummary` JSON object with `total_tokens` set to `total`.
fn usage_json(total: u64, runs: u64) -> serde_json::Value {
    serde_json::json!({
        "input_tokens": 0,
        "output_tokens": 0,
        "cached_tokens": 0,
        "total_tokens": total,
        "cost_usd": serde_json::Value::Null,
        "priced": false,
        "runs": runs,
    })
}

/// `"-"` / `""` / missing → JSON null; otherwise the string value.
fn dash_or_null(row: &serde_json::Value, key: &str) -> serde_json::Value {
    match row.get(key).and_then(|v| v.as_str()) {
        Some("-") | Some("") | None => serde_json::Value::Null,
        Some(s) => serde_json::Value::String(s.to_string()),
    }
}

/// `rupu transcript list` row → `AgentRunRow` wire shape (`/api/runs/agents`).
pub(crate) fn transcript_row_to_agent_run(row: &serde_json::Value) -> serde_json::Value {
    let total = row
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let null = serde_json::Value::Null;
    let mut out = serde_json::json!({
        "run_id": row.get("run_id").cloned().unwrap_or(null.clone()),
        "source": "standalone",
        "agent": row.get("agent").cloned().unwrap_or(null.clone()),
        "session_id": null,
        "trigger_source": null,
        "status": row.get("status").cloned().unwrap_or(null.clone()),
        "started_at": row.get("started_at").cloned().unwrap_or(null.clone()),
        "transcript_path": null,
        "usage": usage_json(total, 1),
        "turns": 0,
        "duration_ms": null,
    });
    // A newer remote's `transcript list` rows carry the customer; copy the
    // keys only when present, so an older remote's rows stay WITHOUT them
    // (the coordinator then knows that host can't be filtered by customer).
    for key in ["customer", "customer_derived"] {
        if let Some(v) = row.get(key) {
            out[key] = v.clone();
        }
    }
    out
}

/// `rupu autoflow history` row → `AutoflowEventRow` wire shape
/// (`/api/runs/autoflows/events`).
pub(crate) fn history_row_to_autoflow_event(row: &serde_json::Value) -> serde_json::Value {
    // event_id must be a stable non-null key for the UI list; prefer the wake
    // id, else synthesize from cycle_id + timestamp.
    let event_id = match row.get("wake").and_then(|v| v.as_str()) {
        Some(w) if w != "-" && !w.is_empty() => w.to_string(),
        _ => format!(
            "{}:{}",
            row.get("cycle_id").and_then(|v| v.as_str()).unwrap_or(""),
            row.get("at").and_then(|v| v.as_str()).unwrap_or(""),
        ),
    };
    let null = serde_json::Value::Null;
    serde_json::json!({
        "event_id": event_id,
        "cycle_id": row.get("cycle_id").cloned().unwrap_or(null.clone()),
        "at": row.get("at").cloned().unwrap_or(null.clone()),
        "kind": row.get("event").cloned().unwrap_or(null.clone()),
        "workflow": dash_or_null(row, "workflow"),
        "issue_display_ref": dash_or_null(row, "issue"),
        "run_id": dash_or_null(row, "run"),
        "status": null,
        "worker_name": dash_or_null(row, "worker"),
        "usage": usage_json(0, 0),
    })
}

/// Aggregate `rupu autoflow history` event rows into `AutoflowCycleRow` wire
/// shapes (`/api/runs/autoflows`), grouped by `cycle_id`, newest-first. The CLI
/// event stream lacks the ran/skipped/failed breakdown, so those are 0.
pub(crate) fn history_rows_to_autoflow_cycles(
    rows: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    use std::collections::BTreeMap;
    // (mode, worker, earliest_at, latest_at, workflows, run_ids)
    type CycleAccum = (
        String,
        Option<String>,
        String,
        String,
        Vec<String>,
        Vec<String>,
    );
    // Preserve first-seen order (rows arrive newest-first from the CLI).
    let mut order: Vec<String> = Vec::new();
    let mut by_cycle: BTreeMap<String, CycleAccum> = BTreeMap::new();
    for row in rows {
        let cycle_id = match row.get("cycle_id").and_then(|v| v.as_str()) {
            Some(c) if !c.is_empty() && c != "-" => c.to_string(),
            _ => continue,
        };
        let at = row
            .get("at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mode = row
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let worker = row
            .get("worker")
            .and_then(|v| v.as_str())
            .filter(|w| *w != "-" && !w.is_empty())
            .map(|w| w.to_string());
        let workflow = row
            .get("workflow")
            .and_then(|v| v.as_str())
            .filter(|w| *w != "-" && !w.is_empty())
            .map(|w| w.to_string());
        let run = row
            .get("run")
            .and_then(|v| v.as_str())
            .filter(|r| *r != "-" && !r.is_empty())
            .map(|r| r.to_string());

        let entry = by_cycle.entry(cycle_id.clone()).or_insert_with(|| {
            order.push(cycle_id.clone());
            (
                mode.clone(),
                worker.clone(),
                at.clone(),
                at.clone(),
                Vec::new(),
                Vec::new(),
            )
        });
        // entry = (mode, worker, earliest_at, latest_at, workflows, run_ids)
        if !at.is_empty() {
            if at < entry.2 {
                entry.2 = at.clone();
            }
            if at > entry.3 {
                entry.3 = at.clone();
            }
        }
        if let Some(w) = workflow {
            if !entry.4.contains(&w) {
                entry.4.push(w);
            }
        }
        if let Some(r) = run {
            if !entry.5.contains(&r) {
                entry.5.push(r);
            }
        }
    }
    order
        .into_iter()
        .map(|cid| {
            let (mode, worker, started_at, finished_at, workflows, run_ids) =
                by_cycle.remove(&cid).unwrap();
            serde_json::json!({
                "cycle_id": cid,
                "mode": mode,
                "worker_name": worker,
                "started_at": started_at,
                "finished_at": finished_at,
                "workflow_count": workflows.len(),
                "ran_cycles": 0,
                "skipped_cycles": 0,
                "failed_cycles": 0,
                "run_ids": run_ids,
                "usage": usage_json(0, 0),
            })
        })
        .collect()
}

// ── RemoteExec trait + types ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct RemoteOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RemoteExecError {
    #[error("ssh spawn failed: {0}")]
    Spawn(String),
    #[error("remote command exited with {code:?}: {stderr}")]
    NonZero { code: Option<i32>, stderr: String },
    /// Only `run_to_file` raises this: the output outgrew its expected size.
    #[error("remote output exceeded {0} bytes")]
    TooLarge(u64),
    /// Only `run_to_file` raises this: the host sent nothing for longer than
    /// the idle bound, so the stream is abandoned. The message already names
    /// the host and the bound.
    #[error("{0}")]
    Idle(String),
    /// Only `run_to_file` raises this: writing the coordinator's own
    /// destination file failed. Not the host's fault, so not `Spawn`.
    #[error("local write failed: {0}")]
    LocalIo(String),
}

/// A pinned, boxed stream of lines from a remote command.
pub(crate) type LineStream = Pin<Box<dyn Stream<Item = std::io::Result<String>> + Send>>;

/// Port: run a command on the remote host.
///
/// The real impl (`SshExec`) shells out to the system `ssh`; tests inject a fake.
#[async_trait::async_trait]
pub(crate) trait RemoteExec: Send + Sync {
    /// Run `remote_command` to completion and collect its output.
    async fn run(&self, remote_command: &str) -> Result<RemoteOutput, RemoteExecError>;

    /// [`run`](Self::run), except that dropping the returned future kills the
    /// remote command (`SshExec`: `kill_on_drop(true)` on the `ssh` child).
    /// Only for side-effect-free reads that may be abandoned: the cached
    /// listing path, whose fetches the listing cache drops on its
    /// `LISTING_MAX_INFLIGHT` bound. Mutations use `run`, so a dropped caller
    /// never cuts one short. The default is `run`, for fakes that hold no
    /// child.
    async fn run_cancellable(&self, remote_command: &str) -> Result<RemoteOutput, RemoteExecError> {
        self.run(remote_command).await
    }

    /// Spawn `remote_command` and return a stream of its stdout lines.
    ///
    /// The ssh child is kept alive for the stream's duration. When the stream
    /// is dropped the child is killed via `kill_on_drop(true)`.
    fn spawn_lines(&self, remote_command: &str) -> Result<LineStream, RemoteExecError>;

    /// Run `remote_command`, writing `stdin` to it (if any), and return its
    /// raw stdout bytes. Binary-safe — unlike `run`, which lossily decodes
    /// UTF-8. A spawn/connection failure is `Spawn`; a nonzero remote exit is
    /// `NonZero { code, stderr }`.
    async fn run_bytes(
        &self,
        remote_command: &str,
        stdin: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, RemoteExecError>;

    /// Run `remote_command` and stream its stdout into `dest` (created or
    /// truncated), failing with `TooLarge` once more than `max_bytes` arrive.
    /// Returns the byte count. On any error `dest` may be left partially
    /// written — the caller owns its cleanup. This default buffers through
    /// `run_bytes` and exists for test doubles; `SshExec` overrides it with a
    /// true stream.
    async fn run_to_file(
        &self,
        remote_command: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> Result<u64, RemoteExecError> {
        let bytes = self.run_bytes(remote_command, None).await?;
        if bytes.len() as u64 > max_bytes {
            return Err(RemoteExecError::TooLarge(max_bytes));
        }
        tokio::fs::write(dest, &bytes)
            .await
            .map_err(|e| RemoteExecError::LocalIo(e.to_string()))?;
        Ok(bytes.len() as u64)
    }
}

// ── Internal stream wrapper ───────────────────────────────────────────────────

/// Owns both the ssh `Child` and the `LinesStream` so the child process is
/// killed when this stream is dropped.
///
/// No `async-stream` macro is used. Both fields are `Unpin`, so the wrapper is
/// `Unpin` too and `poll_next` can delegate to the inner stream without unsafe.
struct SshLineStream {
    /// Kept for its `Drop` impl: `kill_on_drop(true)` kills the child when this
    /// field is dropped.
    _child: tokio::process::Child,
    /// The actual line producer. Stored boxed so `SshLineStream` stays `Unpin`.
    inner: Pin<Box<dyn Stream<Item = std::io::Result<String>> + Send>>,
}

impl Stream for SshLineStream {
    type Item = std::io::Result<String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Both Self and inner are Unpin, so no pin projection needed.
        self.inner.as_mut().poll_next(cx)
    }
}

// ── SshExec real implementation ───────────────────────────────────────────────

pub(crate) struct SshExec {
    pub host: String,
    pub port: Option<u16>,
    pub identity_file: Option<std::path::PathBuf>,
}

impl SshExec {
    /// The `ssh` command for a one-shot `remote_command` (shared by `run` and
    /// `run_cancellable`).
    fn short_call(&self, remote_command: &str) -> tokio::process::Command {
        let argv = ssh_argv(
            &self.host,
            self.port,
            self.identity_file.as_deref(),
            remote_command,
            SHORT_CALL_CONNECT_TIMEOUT_SECS,
        );
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(&argv);
        cmd
    }

    /// Run `cmd` to completion and collect its output.
    async fn collect(mut cmd: tokio::process::Command) -> Result<RemoteOutput, RemoteExecError> {
        let out = cmd
            .output()
            .await
            .map_err(|e| RemoteExecError::Spawn(e.to_string()))?;
        Ok(RemoteOutput {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            success: out.status.success(),
        })
    }

    /// Run `cmd` and stream its stdout into `dest` (created or truncated) in
    /// 64 KiB chunks — never buffering the whole output. Once MORE than
    /// `max_bytes` have arrived the child is killed and `TooLarge` returned;
    /// if no chunk arrives for `idle` — or, once the output ends, the child's
    /// exit or its stderr takes longer than `idle` — the child is killed and
    /// `Idle` returned (a connection that goes silent must not pin the
    /// caller);
    /// a nonzero exit is `NonZero` with the child's stderr. Failures writing
    /// `dest` are `LocalIo`. On any error `dest` may be left partially
    /// written — the caller owns its cleanup. `host` only labels the `Idle`
    /// message.
    async fn stream_to_file(
        mut cmd: tokio::process::Command,
        dest: &Path,
        max_bytes: u64,
        idle: std::time::Duration,
        host: &str,
    ) -> Result<u64, RemoteExecError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let io = |e: std::io::Error| RemoteExecError::Spawn(e.to_string());
        let local = |e: std::io::Error| RemoteExecError::LocalIo(e.to_string());
        // Create the destination before spawning: an unwritable `dest` must
        // not cost the host an ssh connection.
        let mut file = tokio::fs::File::create(dest).await.map_err(local)?;
        let mut child = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(io)?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| RemoteExecError::Spawn("no stdout pipe".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| RemoteExecError::Spawn("no stderr pipe".into()))?;
        // Drain stderr concurrently so a chatty remote cannot fill the pipe
        // and stall stdout.
        let mut stderr_task = tokio::spawn(async move {
            let mut s = Vec::new();
            let _ = stderr.read_to_end(&mut s).await;
            s
        });
        let mut buf = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            // An early `?` drops `child`, and `kill_on_drop` ends the process.
            let n = match tokio::time::timeout(idle, stdout.read(&mut buf)).await {
                Ok(read) => read.map_err(io)?,
                Err(_) => {
                    let _ = child.start_kill();
                    stderr_task.abort();
                    return Err(RemoteExecError::Idle(format!(
                        "no data from {host} for {idle:?}"
                    )));
                }
            };
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > max_bytes {
                // Stop the transfer now. Killing the child closes its stderr,
                // so the reader task ends on its own — abort it rather than
                // await it.
                let _ = child.start_kill();
                stderr_task.abort();
                return Err(RemoteExecError::TooLarge(max_bytes));
            }
            file.write_all(&buf[..n]).await.map_err(local)?;
        }
        file.flush().await.map_err(local)?;
        // The output ended, but a remote that closed stdout and kept running —
        // or a connection that died between EOF and the exit status — would
        // hang `wait()` and the stderr join forever, pinning everyone sharing
        // this pull. Bound both with the same idle timeout.
        let unfinished = || {
            RemoteExecError::Idle(format!(
                "{host} did not finish within {idle:?} of ending its output"
            ))
        };
        let status = match tokio::time::timeout(idle, child.wait()).await {
            Ok(status) => status.map_err(io)?,
            Err(_) => {
                let _ = child.start_kill();
                stderr_task.abort();
                return Err(unfinished());
            }
        };
        let stderr = match tokio::time::timeout(idle, &mut stderr_task).await {
            Ok(joined) => joined.unwrap_or_default(),
            Err(_) => {
                let _ = child.start_kill();
                stderr_task.abort();
                return Err(unfinished());
            }
        };
        if !status.success() {
            return Err(RemoteExecError::NonZero {
                code: status.code(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            });
        }
        Ok(total)
    }
}

#[async_trait::async_trait]
impl RemoteExec for SshExec {
    async fn run(&self, remote_command: &str) -> Result<RemoteOutput, RemoteExecError> {
        Self::collect(self.short_call(remote_command)).await
    }

    async fn run_cancellable(&self, remote_command: &str) -> Result<RemoteOutput, RemoteExecError> {
        let mut cmd = self.short_call(remote_command);
        cmd.kill_on_drop(true);
        Self::collect(cmd).await
    }

    fn spawn_lines(&self, remote_command: &str) -> Result<LineStream, RemoteExecError> {
        use tokio::io::AsyncBufReadExt as _;

        let argv = ssh_argv(
            &self.host,
            self.port,
            self.identity_file.as_deref(),
            remote_command,
            PUMP_CONNECT_TIMEOUT_SECS,
        );
        let mut child = tokio::process::Command::new("ssh")
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| RemoteExecError::Spawn(e.to_string()))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RemoteExecError::Spawn("no stdout pipe".into()))?;
        let reader = tokio::io::BufReader::new(stdout);
        let lines = tokio_stream::wrappers::LinesStream::new(reader.lines());

        // Wrap `_child` + `inner` together so the child is killed when the
        // stream is dropped. No async-stream or unsafe needed.
        let stream = SshLineStream {
            _child: child,
            inner: Box::pin(lines),
        };
        Ok(Box::pin(stream))
    }

    async fn run_bytes(
        &self,
        remote_command: &str,
        stdin: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, RemoteExecError> {
        use tokio::io::AsyncWriteExt;
        let argv = ssh_argv(
            &self.host,
            self.port,
            self.identity_file.as_deref(),
            remote_command,
            SHORT_CALL_CONNECT_TIMEOUT_SECS,
        );
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(&argv)
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| RemoteExecError::Spawn(e.to_string()))?;
        if let Some(bytes) = stdin {
            let mut si = child
                .stdin
                .take()
                .ok_or_else(|| RemoteExecError::Spawn("no stdin pipe".into()))?;
            si.write_all(&bytes)
                .await
                .map_err(|e| RemoteExecError::Spawn(e.to_string()))?;
            si.shutdown()
                .await
                .map_err(|e| RemoteExecError::Spawn(e.to_string()))?;
            drop(si);
        }
        let out = child
            .wait_with_output()
            .await
            .map_err(|e| RemoteExecError::Spawn(e.to_string()))?;
        if !out.status.success() {
            return Err(RemoteExecError::NonZero {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        Ok(out.stdout)
    }

    async fn run_to_file(
        &self,
        remote_command: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> Result<u64, RemoteExecError> {
        let argv = ssh_argv(
            &self.host,
            self.port,
            self.identity_file.as_deref(),
            remote_command,
            SHORT_CALL_CONNECT_TIMEOUT_SECS,
        );
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(&argv);
        Self::stream_to_file(cmd, dest, max_bytes, SSH_PULL_IDLE_TIMEOUT, &self.host).await
    }
}

// ── Tail pump helpers ─────────────────────────────────────────────────────────

/// How often the tail pump polls the remote `run.json` for a terminal status.
///
/// The first tick of [`tokio::time::interval`] fires immediately, so the pump
/// can resolve near-instantly when the run is already terminal (e.g. in tests
/// or when the pump attaches after a fast run).
const PUMP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a tail pump waits for ANY sign that its run exists on the host
/// before giving up and finalizing it as failed.
///
/// `tail -n +1 -F` NEVER exits on its own: it retries missing paths forever.
/// The pump's only two exits are (a) the interval arm observing a terminal
/// `run.json` and (b) the tail stream ending. For a run whose remote process
/// died before creating `$HOME/.rupu/runs/<run_id>/` at all, NEITHER can ever
/// happen — `run.json` never appears, and `tail -F` sits on four paths that
/// never appear either. The pump then spins forever, holding an ssh session
/// and a remote `tail` process. Measured in production: two such pumps
/// outlived their runs by 3h40m and 1h39m.
///
/// (A CANCELLED run is NOT this case and never was: `cancel_run` shells
/// `rupu workflow cancel` on the remote, which writes a terminal status into
/// `run.json`, so the interval arm sees it and the pump exits normally.)
///
/// Deliberately the same five minutes as `rupu-cli`'s `POLL_MAX_STARTUP`, and
/// for the same reason: both are waiting on exactly one event — the remote
/// `rupu` starting the run — so they should give up on it together. Same
/// justification too: ~5x the ~60 s measured for staging a ~50 MB workspace
/// over SSH plus process start, which is enough that a genuinely slow launch
/// still gets mirrored, and short enough that a launch that never happened
/// does not strand an ssh session for hours.
///
/// **What "never seen" must mean.** This deadline is only allowed to fire on
/// the absence of a start, and the pump's two passive signals do not prove
/// that absence on their own: a `==>` header depends on the transcript
/// landing at the ONE `$HOME/.rupu/transcripts/` path this pump tails (a
/// staged workspace carrying its own `.rupu/` moves it), and `run.json` for
/// an agent run is not written until the agent FINISHES. So before firing,
/// the pump asks the host directly ([`probe_run_start_evidence`]); only a
/// definite "no trace of this run" lets the deadline through.
const PUMP_STARTUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Absolute cap on how long a tail pump may live without ever observing a
/// terminal `run.json`.
///
/// Once [`PUMP_STARTUP_DEADLINE`] has been cleared by real evidence the run
/// started, the pump is no longer bounded by a STARTUP timer — a four-hour
/// run must not be cut off by one. It still needs a backstop, though: a run
/// that started and was then SIGKILLed never writes a terminal `run.json`,
/// and `tail -F` never ends, so without this the pump would hold its ssh
/// session forever again. Four hours matches `rupu-cli`'s `POLL_MAX_WALL` —
/// the longest a placed run is ever waited on — so the pump outlives every
/// run it could legitimately be mirroring and no run it could not.
const PUMP_MAX_WALL: std::time::Duration = std::time::Duration::from_secs(4 * 60 * 60);

/// Returns `true` when `status` is a terminal [`rupu_orchestrator::RunStatus`]
/// serialized value.  Mirrors [`RunStatus::is_terminal`] using the
/// `#[serde(rename_all = "snake_case")]` wire form.
fn is_terminal_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "rejected" | "cancelled")
}

/// One-shot terminal transcript catch-up for the tail pump: `cat` the remote
/// transcript and REPLACE the mirrored copy wholesale. The tail stream may be
/// torn down with lines still buffered, so the tailed copy is never trusted
/// as final; this is. A missing remote file (workflow run, or no transcript
/// written) fails the `cat` → skipped, harmless.
async fn pump_catch_up_transcript(
    exec: &dyn RemoteExec,
    mirror: &NodeMirror,
    run_id: &str,
    host_id: &str,
    cat_transcript_cmd: &str,
) {
    if let Ok(t) = exec.run(cat_transcript_cmd).await {
        if t.success && !t.stdout.is_empty() {
            let _ = mirror.replace_transcript(run_id, host_id, &t.stdout).await;
        }
    }
}

/// Section label (and file name) of the usage ledger in [`ledger_pull_command`].
const LEDGER_USAGE: &str = "usage.jsonl";
/// Section label (and file name) of the coverage stream in [`ledger_pull_command`].
const LEDGER_COVERAGE: &str = "coverage.jsonl";
/// Section label (and file name) of the netflow stream in [`ledger_pull_command`]
/// (spec 2026-10-14-rupu-remote-netflow-transport-design.md §N2).
const LEDGER_NETFLOW: &str = "netflow.jsonl";
/// How every [`ledger_pull_command`] starts (tests route on it).
const LEDGER_PULL_PREFIX: &str = "for f in usage.jsonl coverage.jsonl netflow.jsonl;";

/// The pump's terminal ledger pull: the run's `usage.jsonl`, `coverage.jsonl`
/// AND `netflow.jsonl` in ONE ssh invocation, framed like [`batch_cat_command`]
/// (`==> <label> <==`, body, synthetic newline) but with `cat`'s exit status
/// in each trailer (`==> end <status> <==`), so [`split_ledger_pull`] can
/// tell a whole file from one whose read failed part-way. The labels are the
/// bare file names: the paths need `$HOME` expanded remotely, so they cannot
/// go through `shell_escape`, and the label is all the split needs. Callers
/// guarantee [`is_safe_run_id`].
fn ledger_pull_command(run_id: &str) -> String {
    format!(
        "{LEDGER_PULL_PREFIX} do printf '==> %s <==\\n' \"$f\"; cat \"{}/$f\" 2>/dev/null; \
         printf '\\n==> end %s <==\\n' \"$?\"; done",
        remote_run_dir(run_id)
    )
}

/// Inverse of [`ledger_pull_command`]: `label → body` for every file whose
/// trailer arrived carrying exit status `0`. A file whose `cat` failed (an
/// absent file, or a read error mid-file that leaves a truncated body), a
/// trailer with no status, or a section cut off before its trailer is
/// absent from the map: it did not arrive.
fn split_ledger_pull(stdout: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in stdout.split('\n') {
        match parse_tail_marker(line) {
            Some(marker) if marker == "end" || marker.starts_with("end ") => {
                let status = marker.strip_prefix("end").map(str::trim);
                if let Some((label, mut lines)) = current.take() {
                    if status == Some("0") {
                        // Drop the ONE synthetic empty line the command appended.
                        if lines.last() == Some(&"") {
                            lines.pop();
                        }
                        let mut body = lines.join("\n");
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        out.insert(label, body);
                    }
                }
            }
            Some(label) => current = Some((label.to_string(), Vec::new())),
            None => {
                if let Some((_, lines)) = current.as_mut() {
                    lines.push(line);
                }
            }
        }
    }
    out
}

/// One-shot terminal pull of the run's ledgers for the tail pump, in a
/// single ssh round trip ([`ledger_pull_command`]), each atomically REPLACING
/// its mirrored copy.
///
/// **Usage.** The tailed copy is only as fresh as the last poll interval
/// ([`PUMP_POLL_INTERVAL`]) — rows the run wrote just before its terminal
/// `run.json` can still be sitting in the tail stream, or never have reached
/// it. Left alone that is a silent undercount (the usage fold's transcript
/// fallback only covers keys with NO ledger rows), so the remote file is
/// authoritative here, exactly like the terminal transcript catch-up. The
/// replace swaps the inode; the fold rebuilds from the new file and dedups
/// rows by their ULID `id`, so rows the tail already delivered are not
/// counted twice.
///
/// **Coverage.** Same reason: the tail can still be behind, and the last
/// lines are often the unit's final findings. When `run_terminal` (the host's
/// own `run.json` said terminal before this pull, so `rupu run` had finished
/// writing its stream) the replace is marked complete — the signal
/// [`HostConnector::unit_coverage`] reports, and the only one: a copy without
/// it makes the coordinator warn that findings may be missing rather than
/// merge a short stream silently. Riding the usage pull costs no ssh
/// connection of its own (a fan-out finishing together already adds one per
/// unit, and ssh hosts may throttle connection bursts), and it runs BEFORE
/// the transcript catch-up, whose `cat` of a large transcript can outlast
/// [`PUMP_FINALIZE_TIMEOUT`].
///
/// **Netflow.** The run's netflow stream (spec 2026-10-14 §N2) is not
/// tailed — nothing reads it before the run ends — so this pull is the ONLY
/// way it reaches the coordinator. The copy replaces the mirror's and, when
/// `run_terminal`, is confirmed whole; otherwise it is a snapshot the run may
/// still be appending to, marked partial with the reason. The mirror lands
/// either into the global netflow directory and writes the landing record as
/// the terminal `run.json` is mirrored (or at `finish`), so the record exists
/// before any reader sees the run terminal. A netflow section that did not
/// arrive leaves no copy, and the mirror then records the run `unavailable`:
/// an older host without the stream never looks like a unit that made no
/// network calls.
///
/// A section that did not arrive whole (the pull failed or was cut off, or
/// the host's `cat` failed — an absent file, or a read error part-way), or
/// that is empty, leaves that mirrored copy as the tail built it, unmarked.
/// An unsafe `run_id` pulls nothing.
async fn pump_catch_up_ledgers(
    exec: &dyn RemoteExec,
    mirror: &NodeMirror,
    run_id: &str,
    host_id: &str,
    run_terminal: bool,
) {
    // `$HOME` must expand remotely, so the path is interpolated unquoted —
    // `run_id` therefore has to be shell-safe (the pump's other commands rely
    // on the same invariant; this one re-checks rather than assumes).
    if !is_safe_run_id(run_id) {
        return;
    }
    let out = match exec.run(&ledger_pull_command(run_id)).await {
        Ok(out) => out,
        Err(e) => {
            tracing::warn!(host_id, run_id, error = %e, "terminal ledger pull failed");
            return;
        }
    };
    if !out.success {
        // The loop's own commands cannot fail it, so this is the transport
        // (a throttled or dropped connection): whatever arrived whole below
        // still counts, the rest stays as the tail delivered it.
        tracing::warn!(
            host_id,
            run_id,
            stderr = %out.stderr.trim(),
            "terminal ledger pull failed; mirrored ledgers it did not deliver stay as tailed"
        );
    }
    // A section is whole only when its trailer arrived with `cat`'s exit
    // status 0, whatever the ssh exit status says about the rest.
    let sections = split_ledger_pull(&out.stdout);
    if let Some(usage) = sections.get(LEDGER_USAGE).filter(|b| !b.is_empty()) {
        let _ = mirror.replace_usage_ledger(run_id, host_id, usage).await;
    }
    // No coverage section (or an empty one) is ordinary for a workflow run,
    // which writes no stream; for a unit, the read reports it not complete.
    if let Some(coverage) = sections.get(LEDGER_COVERAGE).filter(|b| !b.is_empty()) {
        if let Err(e) = mirror
            .replace_coverage(run_id, host_id, coverage, run_terminal)
            .await
        {
            tracing::warn!(host_id, run_id, error = %e, "terminal coverage replace failed");
        }
    }
    // The netflow stream is never tailed, so there is no earlier copy to
    // keep: a section that did not arrive (an older host without the file,
    // a cat that failed part-way) writes nothing, and the mirror lands the
    // run `unavailable` at terminal.
    if let Some(netflow) = sections.get(LEDGER_NETFLOW).filter(|b| !b.is_empty()) {
        let reason = (!run_terminal).then(|| {
            "the host's run.json was not terminal when its netflow was pulled".to_string()
        });
        if let Err(e) = mirror
            .replace_netflow(run_id, host_id, netflow, run_terminal, reason)
            .await
        {
            tracing::warn!(host_id, run_id, error = %e, "terminal netflow replace failed");
        }
    }
}

/// Spec §6.1 step 3: one ssh invocation that prints the pump's own
/// `==> <path> <==` header, the file, then a synthetic newline + `==> end <==`
/// for every path. The synthetic newline guarantees the end marker starts a
/// fresh line even when the file's last line is torn; `split_batched_cat`
/// removes it again.
pub(crate) fn batch_cat_command(paths: &[String]) -> String {
    let mut cmd = String::from("for p in");
    for p in paths {
        cmd.push(' ');
        cmd.push_str(&shell_escape(p));
    }
    cmd.push_str(
        "; do printf '==> %s <==\\n' \"$p\"; cat \"$p\" 2>/dev/null; printf '\\n==> end <==\\n'; done",
    );
    cmd
}

/// Inverse of [`batch_cat_command`]: `path → body` for every file whose end
/// marker arrived. A file cut off mid-stream is absent from the map, so the
/// caller leaves its cache untouched and unmarked (§6.2).
pub(crate) fn split_batched_cat(stdout: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    for line in stdout.split('\n') {
        match parse_tail_marker(line) {
            Some("end") => {
                if let Some((path, mut lines)) = current.take() {
                    // Drop the ONE synthetic empty line the command appended.
                    if lines.last() == Some(&"") {
                        lines.pop();
                    }
                    let mut body = lines.join("\n");
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    out.insert(path, body);
                }
            }
            Some(path) => current = Some((path.to_string(), Vec::new())),
            None => {
                if let Some((_, lines)) = current.as_mut() {
                    lines.push(line);
                }
            }
        }
    }
    out
}

/// Spec §6: pull every step transcript the run's artifacts recorded into the
/// host's cache, in one ssh round trip, marking each complete. Best-effort:
/// a failure leaves files unmarked for the on-demand retry (§4.2).
///
/// This pull is AUTHORITATIVE and always wins — including over a viewer's live
/// tail on the same file. Because its result is marked `.complete`, after
/// which the read path serves the cache verbatim and `subscribe` refuses to
/// tail it, a wrong byte written here is never repaired. So the feed is
/// RETIRED first (`LazyTailRegistry::retire`) and this becomes the file's only
/// writer; the write itself is then the ordinary atomic tmp+rename. Sharing
/// the file with a live feed instead — whichever way round — lets its
/// in-flight lines land after the authoritative body, or its first-line
/// truncate land on top of it.
///
/// Retiring does not disconnect the viewers: their `TranscriptTail` reads the
/// cache by PATH at a byte offset, and after the rename that path holds the
/// authoritative body — a superset of the replay they already received.
///
/// The disk work runs on tokio's blocking pool: one hop for the scan
/// ([`step_transcript_pull_targets`]), then one per file written, each
/// awaited only after its `retire` returned.
async fn pump_pull_step_transcripts(
    exec: &dyn RemoteExec,
    mirror: &NodeMirror,
    lazy: &crate::host::lazy_tail::LazyTailRegistry,
    run_id: &str,
    host_id: &str,
) {
    let scan = {
        let store = Arc::clone(mirror.run_store());
        let global = mirror.global_dir();
        let agent_mirror = mirror.transcript_mirror_path(run_id);
        let (run_id, host_id) = (run_id.to_owned(), host_id.to_owned());
        blocking_host(move || {
            Ok(step_transcript_pull_targets(
                &store,
                &global,
                &agent_mirror,
                &host_id,
                &run_id,
            ))
        })
    };
    let targets = match scan.await {
        Ok(targets) => targets,
        Err(e) => {
            tracing::warn!(host_id, run_id, error = %e, "terminal transcript pull: scan failed; left for on-demand retry");
            return;
        }
    };
    if targets.is_empty() {
        return;
    }
    let remotes: Vec<String> = targets.iter().map(|(r, _)| r.clone()).collect();
    let Ok(out) = exec.run(&batch_cat_command(&remotes)).await else {
        return;
    };
    let mut files = split_batched_cat(&out.stdout);
    for (remote, cache) in &targets {
        if let Some(body) = files.remove(remote) {
            // Sole-writer handoff: stop any feed and wait for it to really
            // stop before replacing the file. retire is a no-op on an unknown path.
            lazy.retire(cache).await;
            if let Err(e) = write_cache_file(cache.clone(), body, true).await {
                tracing::warn!(host_id, run_id, cache = %cache.display(), error = %e, "terminal transcript pull: cache write failed");
            }
        } else {
            tracing::warn!(
                host_id,
                run_id,
                remote,
                "terminal transcript pull did not deliver this file; left for on-demand retry"
            );
        }
    }
}

/// `(remote path, cache path)` for every step transcript `run_id`'s own
/// artifacts record that [`pump_pull_step_transcripts`] still has to pull:
/// not the run's own agent transcript (`agent_mirror`, which
/// `pump_catch_up_transcript` owns), not a path with no cache mapping, and
/// not a cache already marked complete. Reads the run store and stats the
/// marks, so it runs on the blocking pool.
fn step_transcript_pull_targets(
    store: &RunStore,
    global: &Path,
    agent_mirror: &Path,
    host_id: &str,
    run_id: &str,
) -> Vec<(String, PathBuf)> {
    let mut targets = Vec::new();
    for recorded in crate::host::transcript_paths::recorded_transcript_paths(store, run_id) {
        if recorded == agent_mirror {
            continue; // handled by pump_catch_up_transcript
        }
        let Some(cache) = crate::host::transcript_paths::cache_path(global, host_id, &recorded)
        else {
            continue;
        };
        if crate::host::transcript_paths::is_complete(&cache) {
            continue;
        }
        if let Some(remote) = recorded.to_str() {
            targets.push((remote.to_string(), cache));
        }
    }
    targets
}

/// The blocking body of [`SshHostConnector::authorize_remote_transcript`].
fn authorize_remote_transcript_blocking(
    store: &RunStore,
    global: &Path,
    host_id: &str,
    run_id: &str,
    recorded: &Path,
) -> Result<PathBuf, HostConnectorError> {
    let cache =
        crate::host::transcript_paths::cache_path(global, host_id, recorded).ok_or_else(|| {
            HostConnectorError::Invalid(format!("not a transcript path: {}", recorded.display()))
        })?;
    let rec = store
        .load(run_id)
        .map_err(|_| HostConnectorError::NotFound(run_id.to_string()))?;
    if rec.worker_id.as_deref() != Some(host_id) {
        return Err(HostConnectorError::Invalid(format!(
            "run {run_id} does not belong to host {host_id}"
        )));
    }
    let claimed = crate::host::transcript_paths::recorded_transcript_paths(store, run_id);
    if !claimed.iter().any(|p| p == recorded) {
        return Err(HostConnectorError::Invalid(format!(
            "run {run_id} did not record transcript {}",
            recorded.display()
        )));
    }
    Ok(cache)
}

/// What one [`pump_finalize_if_terminal`] probe learned about the run.
///
/// The pump needs BOTH bits this carries. `Finalized` is its exit condition;
/// `Absent` vs `Alive` is how it tells "the host has no record of this run at
/// all" from "the run exists and is still working", which is what
/// [`PUMP_STARTUP_DEADLINE`] is bounded against. Folding those two into one
/// `false` is what left the pump with no way to distinguish a run that had
/// not started yet from one that never would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PumpProbe {
    /// `run.json` could not be read (missing, unreachable, empty, unparseable).
    Absent,
    /// `run.json` was read and its status is non-terminal — the run exists.
    Alive,
    /// `run.json` was read, its status is terminal, and the run was finished.
    Finalized,
}

/// One terminal-status probe for the tail pump: `cat run.json`; if the status
/// is terminal, replace the usage ledger, mirror the record, catch up the
/// transcripts, and `finish` the run. Returns [`PumpProbe::Finalized`] when
/// the run was finalized (the pump should stop). Shared by the pump's interval
/// tick and its dispatcher nudge so both paths finalize identically.
async fn pump_finalize_if_terminal(
    exec: &dyn RemoteExec,
    mirror: &NodeMirror,
    lazy: &crate::host::lazy_tail::LazyTailRegistry,
    run_id: &str,
    host_id: &str,
    cat_cmd: &str,
    cat_transcript_cmd: &str,
) -> PumpProbe {
    let Ok(out) = exec.run(cat_cmd).await else {
        return PumpProbe::Absent;
    };
    if !out.success || out.stdout.trim().is_empty() {
        return PumpProbe::Absent;
    }
    let trimmed = out.stdout.trim().to_string();
    let Ok(rec) = serde_json::from_str::<serde_json::Value>(&trimmed) else {
        return PumpProbe::Absent;
    };
    let Some(status) = rec.get("status").and_then(|v| v.as_str()) else {
        return PumpProbe::Absent;
    };
    if !is_terminal_status(status) {
        // The host HAS a record for this run — it is simply not done. Mirror
        // it (spec §5.2) so the local record carries the live active step,
        // then clear the startup deadline.
        let _ = mirror
            .append(run_id, host_id, ArtifactFile::RunJson, &trimmed)
            .await;
        return PumpProbe::Alive;
    }
    let status = status.to_string();
    // The authoritative ledger replace goes BEFORE the terminal `run.json` is
    // mirrored: the usage fold seals a terminal run on what it reads, so a
    // reader must never see "terminal" next to the tailed (possibly short)
    // ledger. The replace only needs the run to exist with this worker id,
    // which `create_run` already guaranteed. The same round trip brings the
    // complete coverage and netflow streams, ahead of the (possibly slow)
    // transcript work; mirroring the terminal `run.json` below is what lands
    // the netflow copy and writes its landing record.
    pump_catch_up_ledgers(exec, mirror, run_id, host_id, true).await;
    let _ = mirror
        .append(run_id, host_id, ArtifactFile::RunJson, &trimmed)
        .await;
    // Before `finish`, so the synthesized step-result row sees the complete
    // transcript on disk.
    pump_catch_up_transcript(exec, mirror, run_id, host_id, cat_transcript_cmd).await;
    pump_pull_step_transcripts(exec, mirror, lazy, run_id, host_id).await;
    let _ = mirror.finish(run_id, host_id, &status).await;
    PumpProbe::Finalized
}

/// Map a [`RemoteExecError`] from `run_bytes` to the corresponding
/// [`HostConnectorError`]: a spawn/connection failure (ssh binary missing,
/// no route to host, etc.) is `Unreachable`; a nonzero exit from the remote
/// `rupu __workspace` helper is `Remote(code, stderr)`; for a streamed
/// `run_to_file` pull, one that outgrew its expected size or failed writing
/// the coordinator's own file is `Invalid`, and one that went silent is
/// `Unreachable`.
fn map_remote_err(e: RemoteExecError) -> HostConnectorError {
    match e {
        RemoteExecError::Spawn(m) => HostConnectorError::Unreachable(m),
        RemoteExecError::NonZero { code, stderr } => {
            HostConnectorError::Remote(code.unwrap_or(-1) as u16, stderr)
        }
        RemoteExecError::TooLarge(n) => {
            HostConnectorError::Invalid(format!("remote output exceeded its expected {n} bytes"))
        }
        RemoteExecError::Idle(m) => HostConnectorError::Unreachable(m),
        RemoteExecError::LocalIo(m) => {
            HostConnectorError::Invalid(format!("local write failed: {m}"))
        }
    }
}

/// Classify a nonzero-exit `rupu workflow|session|transcript <verb>` failure
/// from [`SshHostConnector::remote_workflow`] / `remote_session` /
/// `remote_transcript`.
///
/// Those three helpers previously mapped EVERY nonzero exit to
/// `Unreachable`, which is right for an actual SSH/transport failure but
/// wrong for a load-bearing safety refusal the remote CLI printed to
/// stderr and exited nonzero for — e.g. "is managed by session", "is not
/// terminal", or the standalone-transcript liveness guard's "appears to
/// still be running". `Unreachable` lands the caller in the generic
/// `other => 500` arm of `map_host_mutate_err` / `map_host_session_mutate_err`
/// / `map_host_transcript_mutate_err`, silently downgrading an intentional
/// 409 refusal into an opaque server error. Recognize those refusal shapes
/// here and reclassify as `Invalid`, which those three mapping functions
/// already turn into a 409 — the same status code the LOCAL (non-SSH) branch
/// returns for the identical refusal.
fn classify_remote_cli_failure(stderr: &str) -> HostConnectorError {
    let lower = stderr.to_ascii_lowercase();
    const REFUSAL_MARKERS: &[&str] = &[
        "is managed by session",
        "is not terminal",
        "cancel it first",
        "still running",
        "appears to be running",
        "while the worker is still running",
    ];
    if REFUSAL_MARKERS.iter().any(|m| lower.contains(m)) {
        HostConnectorError::Invalid(stderr.trim().to_string())
    } else {
        HostConnectorError::Unreachable(stderr.trim().to_string())
    }
}

/// Whether a failed remote command failed in the ssh TRANSPORT (connect,
/// resolve, auth, host key, or the ssh binary itself) rather than in the
/// remote `rupu`. ssh reports these itself on stderr (exit 255) before the
/// remote command ever runs; `RemoteOutput` carries no exit code, so the
/// markers are what tells "this host is down" from "this host's rupu is too
/// old to answer". The listing cache's own bound counts too: a listing with
/// no answer after `LISTING_MAX_INFLIGHT` is a hung host, not an old rupu
/// (which fails fast).
fn is_ssh_transport_failure(stderr: &str) -> bool {
    const MARKERS: &[&str] = &[
        "ssh: ", // "ssh: connect to host …", "ssh: Could not resolve hostname …"
        "ssh spawn failed",
        "connection closed by",
        "connection reset by",
        "connection refused",
        "connection timed out",
        "operation timed out",
        "no route to host",
        "kex_exchange_identification",
        "permission denied (publickey",
        "host key verification failed",
        // Mid-session drops (the connection came up, then died):
        "closed by remote host", // "Connection to <host> closed by remote host."
        "not responding",        // "Timeout, server <host> not responding."
        "broken pipe",           // "client_loop: send disconnect: Broken pipe"
        "received disconnect",   // "Received disconnect from <ip> port 22:…"
        // `listing_cache::LISTING_MAX_INFLIGHT` fired: no answer at all.
        "listing took longer than",
    ];
    let lower = stderr.to_ascii_lowercase();
    MARKERS.iter().any(|m| lower.contains(m))
}

/// The error a remote `rupu` command that exited nonzero stands for: the
/// ONE place a per-host read tells a host that is down from one that
/// answered. ssh itself exits nonzero and says why on `stderr` when the
/// transport failed ([`is_ssh_transport_failure`]) — the remote command
/// never ran, the host is `Unreachable` (a 502, shown offline). Anything
/// else is the remote rupu's own failure, in its own words: `Remote(0,
/// stderr)` (`RemoteOutput` carries no exit code).
fn nonzero_exit(stderr: String) -> HostConnectorError {
    if is_ssh_transport_failure(&stderr) {
        HostConnectorError::Unreachable(stderr)
    } else {
        HostConnectorError::Remote(0, stderr)
    }
}

/// Classify a failed remote `rupu run list` ([`run_list_command`]).
///
/// - a remote rupu that FAILED and advertises [`CAP_RUN_LIST`] (its stderr
///   carries [`RUN_LIST_SUPPORTED`] — checked first: the marker proves the
///   remote shell ran) is `Invalid` carrying the remote's
///   error as-is — 501 "unavailable: <its reason>", never mislabelled as a
///   missing command nor as a host that is down;
/// - otherwise an ssh transport failure (host down) passes through as
///   `Unreachable` (offline);
/// - anything else — a remote whose `rupu __features` doesn't list the
///   feature (or predates `__features`), or whose listing printed something
///   other than the JSON report — predates the command: `Unsupported`
///   ("needs a newer rupu"), so the freshness strip never reads it as zero
///   runs.
///
/// A capability gate, not a guess from the error text.
fn run_list_failure(host_id: &str, e: HostConnectorError) -> HostConnectorError {
    match e {
        // Checked FIRST: the marker proves the remote shell ran, so the
        // failure is the remote rupu's own — even if its error text happens
        // to contain a transport phrase ("broken pipe", "connection refused"
        // from something it talked to) — never an offline host.
        HostConnectorError::Unreachable(msg) | HostConnectorError::Remote(_, msg)
            if msg.contains(RUN_LIST_SUPPORTED) =>
        {
            let reason: Vec<&str> = msg
                .lines()
                .filter(|l| l.trim() != RUN_LIST_SUPPORTED)
                .collect();
            HostConnectorError::Invalid(reason.join("\n").trim().to_string())
        }
        // `nonzero_exit` already read the transport markers: an
        // `Unreachable` here is a host that is down.
        down @ HostConnectorError::Unreachable(_) => down,
        other => HostConnectorError::Unsupported(format!(
            "remote host {host_id} does not support `rupu run list` \
             (it doesn't advertise `{CAP_RUN_LIST}`): {other}"
        )),
    }
}

// ── SshHostConnector ──────────────────────────────────────────────────────────

/// [`HostConnector`] backed by SSH transport.
///
/// Dispatches workflow/agent runs as detached remote processes (see
/// [`Self::detach_launch`] for the exact wrapper: `cd` into the staged
/// working dir when there is one, `setsid` when the remote host has it or
/// `nohup` otherwise (macOS fleet hosts ship no `setsid`), stdin/stdout to
/// `/dev/null`, stderr to a per-run `launch.log`), mirrors their artifact
/// files via an `ssh tail -f` pump that routes `==>` file headers to the right
/// [`ArtifactFile`] variant, and issues control operations as one-shot
/// remote `rupu workflow` commands.  Auth is entirely delegated to the
/// system `ssh`; rupu stores no key material.
pub(crate) struct SshHostConnector {
    pub host_id: String,
    pub exec: Arc<dyn RemoteExec>,
    pub mirror: Arc<NodeMirror>,
    pub run_store: Arc<RunStore>,
    /// Live tail pumps by run id — see [`PumpHandle`]. Entries are inserted
    /// by `spawn_tail_pump` and removed by the pump task itself when its
    /// terminal work is done, so an absent entry means "nothing to wait for".
    pumps: Arc<std::sync::Mutex<std::collections::HashMap<String, PumpHandle>>>,
    /// Shared registry of live `tail -F` feeds into the transcript cache
    /// (spec §5.1) — see [`ensure_transcript_feed`].
    lazy: Arc<crate::host::lazy_tail::LazyTailRegistry>,
    /// Short-lived single-flight cache of listing commands (`run list`,
    /// `autoflow history`, `transcript list`, `session list`) — see
    /// [`crate::host::listing_cache`]. Cleared by every mutating method.
    listings: crate::host::listing_cache::ListingCache,
    /// The shipped skills this host confirmed it holds — see
    /// [`HostConnector::ship_skills`].
    ship_memo: ShipMemo,
}

/// The dispatcher-facing side of one tail pump.
///
/// `done` flips to `true` (or its sender drops) once the pump has finished
/// its terminal work — final transcript catch-up, `run.json` mirror, and
/// `NodeMirror::finish`. `nudge` asks the pump to probe for a terminal
/// status NOW instead of at its next [`PUMP_POLL_INTERVAL`] tick; the
/// dispatcher fires it when its own `get_run` poll has already observed
/// terminal, so the join costs two ssh round-trips rather than up to an
/// extra interval.
#[derive(Clone)]
struct PumpHandle {
    done: tokio::sync::watch::Receiver<bool>,
    nudge: Arc<tokio::sync::Notify>,
}

/// Upper bound on how long [`HostConnector::await_run_mirror`] waits for a
/// pump's terminal work. This is a cap on waiting for a REAL completion
/// signal, not a delay: the normal path resolves in ~two ssh round-trips
/// (`cat` transcript + `cat run.json`), and the bound only bites when the
/// host went unresponsive mid-finalization — where hanging the dispatching
/// CLI forever would be worse than a logged, explicitly-incomplete mirror.
const PUMP_FINALIZE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Rename a `session show` report `item`'s human-table field labels to the
/// API's, so a remote session renders through the same client code as a
/// local one.
///
/// Only the labels that actually differ are touched (`agent` → `agent_name`,
/// `provider` → `provider_name`); every other key passes through untouched,
/// so a newer remote reporting extra fields is not silently truncated here.
/// `usage` is deliberately not computed — this connector has no pricing.
fn session_item_to_api_shape(item: &serde_json::Value) -> serde_json::Value {
    let mut out = item.clone();
    let Some(map) = out.as_object_mut() else {
        return out;
    };
    for (from, to) in [("agent", "agent_name"), ("provider", "provider_name")] {
        if let Some(v) = map.remove(from) {
            map.insert(to.to_string(), v);
        }
    }
    // `runs` belongs to the dedicated `session_runs` surface, not the detail
    // body (the API session DTO has no such field).
    map.remove("runs");
    map.entry("scope")
        .or_insert_with(|| serde_json::Value::String("active".into()));
    serde_json::Value::Object(map.clone())
}

/// How [`exec_rupu_json`] runs its remote command.
#[derive(Clone, Copy)]
enum ExecMode {
    /// [`RemoteExec::run`]: the command runs to completion even if the caller
    /// goes away. Everything except the cached listings.
    ToCompletion,
    /// [`RemoteExec::run_cancellable`]: dropping the call kills the `ssh`
    /// child. Only [`SshHostConnector::cached_rows`] (side-effect-free
    /// listings the listing cache may abandon).
    Cancellable,
}

/// Run `rupu <argv…>` over `exec` and parse its JSON stdout. A free function
/// (owned `exec` and argv) so the listing cache can hold the future as
/// `'static`. [`SshHostConnector::remote_json`] delegates here.
async fn exec_rupu_json(
    exec: Arc<dyn RemoteExec>,
    argv: Vec<String>,
    mode: ExecMode,
) -> Result<serde_json::Value, HostConnectorError> {
    let owned: Vec<String> = std::iter::once("rupu".to_string())
        .chain(argv.iter().cloned())
        .collect();
    exec_json(exec, build_remote_command(&owned), argv.join(" "), mode).await
}

/// Run the remote shell command `cmd` over `exec` and parse its JSON stdout;
/// `label` names it (`rupu <label>`) in a parse error.
async fn exec_json(
    exec: Arc<dyn RemoteExec>,
    cmd: String,
    label: String,
    mode: ExecMode,
) -> Result<serde_json::Value, HostConnectorError> {
    let out = match mode {
        ExecMode::ToCompletion => exec.run(&cmd).await,
        ExecMode::Cancellable => exec.run_cancellable(&cmd).await,
    }
    .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
    if !out.success {
        return Err(nonzero_exit(out.stderr));
    }
    serde_json::from_str(out.stdout.trim())
        .map_err(|e| HostConnectorError::Remote(0, format!("parse `rupu {label}` output: {e}")))
}

/// The `rows` array of a CLI `--format json` report (empty when absent).
fn json_rows(parsed: &serde_json::Value) -> Vec<serde_json::Value> {
    parsed
        .get("rows")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
}

impl SshHostConnector {
    /// Construct a new connector.
    ///
    /// No `pricing` parameter: `get_run` shells the remote CLI, which
    /// resolves pricing from the *remote* host's own config — this
    /// connector no longer computes usage/cost locally (that was
    /// `mirror_get_run`'s job; see `get_run`'s doc comment).
    pub fn new(
        host_id: impl Into<String>,
        exec: Arc<dyn RemoteExec>,
        mirror: Arc<NodeMirror>,
        run_store: Arc<RunStore>,
    ) -> Self {
        let lazy = Arc::new(crate::host::lazy_tail::LazyTailRegistry::new(Arc::clone(
            &exec,
        )));
        Self {
            host_id: host_id.into(),
            exec,
            mirror,
            run_store,
            pumps: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            lazy,
            listings: Default::default(),
            ship_memo: ShipMemo::default(),
        }
    }

    /// The CP global dir, derived exactly as `NodeMirror::transcript_mirror_path`
    /// derives it: the run store root is `<global>/runs`.
    fn global_dir(&self) -> PathBuf {
        crate::host::transcript_paths::global_dir_of(&self.run_store)
    }

    /// Spec §3.3: a remote read is scoped to a run. `run_id` must be a run
    /// this host executed (`worker_id`), and `recorded` must be a path that
    /// run's own artifacts claim. Returns the cache path the file serves
    /// from. Never touches the remote. The run-store reads make one hop to
    /// the blocking pool.
    pub(crate) async fn authorize_remote_transcript(
        &self,
        run_id: &str,
        recorded: &Path,
    ) -> Result<PathBuf, HostConnectorError> {
        let (store, global, host_id) = (
            Arc::clone(&self.run_store),
            self.global_dir(),
            self.host_id.clone(),
        );
        let (run_id, recorded) = (run_id.to_owned(), recorded.to_path_buf());
        blocking_host(move || {
            authorize_remote_transcript_blocking(&store, &global, &host_id, &run_id, &recorded)
        })
        .await
    }

    /// Wrap a shell-escaped remote control command (`rupu workflow resume`)
    /// so it is detached and survives the SSH session closing. Plain
    /// wrapper: no cwd, no log — the run it resumes already has its
    /// lifecycle on the host. Launches use [`Self::detach_launch`].
    ///
    /// Detaches via `setsid` when the remote shell has it, else falls back
    /// to `nohup` (macOS fleet hosts ship no `setsid`) — see
    /// [`detach_fragment`].
    fn detach(remote_cmd: &str) -> String {
        detach_fragment(remote_cmd, "2>&1")
    }

    /// Wrap a shell-escaped remote launch (`rupu run …` / `rupu workflow run
    /// …`) so the run is detached, executes in `working_dir` when one was
    /// staged, and leaves its stderr on the host where a dead launch can be
    /// read back ([`HostConnector::launch_diagnostics`]).
    ///
    /// Shape (one line; `<log>` = `$HOME/.rupu/runs/<run_id>/launch.log`):
    ///
    /// ```text
    /// mkdir -p $HOME/.rupu/runs/<run_id> && (umask 077; : > <log>) && \
    ///   cd '<working_dir>' && (if command -v setsid >/dev/null 2>&1; then \
    ///     setsid <remote_cmd> </dev/null >/dev/null 2>><log> & \
    ///   else \
    ///     nohup <remote_cmd> </dev/null >/dev/null 2>><log> & \
    ///   fi)
    /// ```
    ///
    /// with the `cd '<working_dir>' &&` segment present only when
    /// `working_dir` is `Some`. Each piece is load-bearing:
    ///
    /// - **`cd` before the launch.** `rupu run` resolves its workspace from
    ///   the process cwd (`std::env::current_dir()` → workspace upsert →
    ///   `workspace_path`). Without the `cd` a `workspace: sync` step stages
    ///   its tree and then runs the agent in the login `$HOME` — the delta is
    ///   collected from a directory the agent never touched. `None` keeps
    ///   the self-contained path's cwd exactly as before.
    /// - **`setsid` when present, `nohup` otherwise** ([`detach_fragment`]).
    ///   macOS ships no `setsid`, so an unconditional `setsid` killed every
    ///   launch onto a macOS fleet host instantly with `command not found`;
    ///   the surrounding subshell + `&` already double-forks and stdin/stdout
    ///   are already redirected, so `nohup` alone is enough to survive the
    ///   ssh session closing.
    /// - **Only that branch is backgrounded** — the `mkdir`/log-create/`cd`
    ///   run in the ssh session's foreground, so a failure there (staged dir
    ///   vanished, unwritable `$HOME`) is a non-zero ssh exit that the
    ///   launch reports, instead of a "successful" detach with no process
    ///   behind it. The subshell exits immediately after backgrounding;
    ///   nothing keeps the ssh channel open.
    /// - **stderr → per-run log, stdout → `/dev/null`.** Everything a dying
    ///   `rupu` prints (`Error: …`, clap usage, `warn`-level tracing) goes
    ///   to stderr; stdout for an agent run is the rendered transcript, which
    ///   the tail pump already mirrors. The log lives inside the run dir so
    ///   it is removed with the run, and it is created at mode 0600 (the
    ///   `umask 077` is scoped to its own subshell, so the launched process
    ///   inherits the login umask — files the agent writes into the staged
    ///   tree keep their normal modes). The run dir is pre-created here;
    ///   `RunStore::create` uses `create_dir_all` and keys existence on
    ///   `run.json`, and `RunStore::list` skips dirs without one, so a
    ///   pre-existing empty dir changes nothing for the remote `rupu`.
    ///
    /// **Trust boundary.** `working_dir` is remote output (`stage_workspace`
    /// echoes the host's stdout) and is `shell_escape`d — any content is
    /// inert inside the single quotes. `run_id` is interpolated RAW into the
    /// `$HOME/...` paths because `$HOME` must expand on the remote shell;
    /// that is only safe under [`is_safe_run_id`], which this checks and
    /// refuses to build the command without. Launch ids are minted locally
    /// (`run_<ULID>`) so the refusal never fires in practice; it is the
    /// invariant made explicit at the point that depends on it.
    fn detach_launch(
        remote_cmd: &str,
        run_id: &str,
        working_dir: Option<&str>,
    ) -> Result<String, HostConnectorError> {
        Self::detach_launch_with(run_id, working_dir, |redirect| {
            detach_fragment(remote_cmd, redirect)
        })
    }

    /// [`Self::detach_launch`] for a typed launch: the command is `argv`
    /// rendered for `rupu` ([`RunArgv::to_shell`]). When a remote predating
    /// `--codename` would need a different command line (the codename as
    /// `RUPU_CODENAME`, [`RunArgv::for_peer`]), the remote picks between the
    /// two by its own `rupu __features` in the same ssh session — the same
    /// one-command pattern as [`resume_command`] — and the legacy branch
    /// prints [`LAUNCH_CODENAME_ENV`] so the launch can say which ran.
    ///
    /// The remote's feature report is captured once, into `$f`, and both
    /// gates read it.
    ///
    /// A launch needing a feature is wrapped in its [`LAUNCH_GATES`] as a
    /// backstop: for workflow-step skills and the messaging flags,
    /// `launch_agent` has already sent the same gates as their own command
    /// ([`Self::launch_gate_command`]) before creating the mirror run. A
    /// skill bundle is gated in the launch command only: a dispatched
    /// unit's ship already asked, and a direct launch, or a host rolled back
    /// since, must be refused rather than die on an unknown flag.
    fn detach_launch_argv(
        argv: &RunArgv,
        run_id: &str,
        working_dir: Option<&str>,
    ) -> Result<String, HostConnectorError> {
        let current = argv.to_shell("rupu");
        let (legacy, _) = argv.for_peer(&FeatureSet::shell_peer(Vec::<String>::new()));
        let legacy = legacy.to_shell("rupu");
        let gates: Vec<(&str, &str)> = launch_gates(argv).map(|g| (g.feature, g.marker)).collect();
        if legacy == current && gates.is_empty() {
            return Self::detach_launch(&current, run_id, working_dir);
        }
        let launch = |redirect: &str| {
            if legacy == current {
                detach_fragment(&current, redirect)
            } else {
                format!(
                    "if {}; then {}; else echo {}; {}; fi",
                    features_list(CAP_RUN_CODENAME_FLAG),
                    detach_fragment(&current, redirect),
                    shell_escape(LAUNCH_CODENAME_ENV),
                    detach_fragment(&legacy, redirect),
                )
            }
        };
        if gates.is_empty() {
            return Self::detach_launch_with(run_id, working_dir, |redirect| {
                format!("{}; {}", features_capture(), launch(redirect))
            });
        }
        let launch = Self::detach_launch_with(run_id, working_dir, launch)?;
        Ok(feature_gate(&gates, &launch))
    }

    /// [`feature_gate`] for shipped skills: runs `then` only when the
    /// remote lists [`CAP_AGENT_SKILL_BUNDLE`], else prints
    /// [`SKILLS_BUNDLE_UNSUPPORTED`].
    fn skills_bundle_gate(then: &str) -> String {
        feature_gate(&[(CAP_AGENT_SKILL_BUNDLE, SKILLS_BUNDLE_UNSUPPORTED)], then)
    }

    /// Send the skills of `pending` this host lacks. One command asks
    /// (`rupu __skills missing`, behind [`Self::skills_bundle_gate`]) and one
    /// sends (`rupu __skills receive`, stdin is [`encode_stream`]'s framing):
    /// `run_bytes` isn't duplex, so the two can't share a connection. The
    /// gate's marker is a [`Transfer::Downgrade`], which the memo remembers
    /// for the connector's life.
    async fn ship_pending(
        &self,
        pending: Vec<Arc<PackedSkill>>,
    ) -> Result<Transfer, HostConnectorError> {
        let who = format!("host {}", self.host_id);
        let refs: Vec<String> = pending.iter().map(|p| ref_arg(p)).collect();
        let argv: Vec<String> = ["rupu", "__skills", "missing"]
            .into_iter()
            .map(String::from)
            .chain(refs.iter().cloned())
            .collect();
        let out = self
            .exec
            .run(&Self::skills_bundle_gate(&build_remote_command(&argv)))
            .await
            .map_err(|e| HostConnectorError::Unreachable(format!("{who}: {e}")))?;
        if out
            .stdout
            .lines()
            .any(|l| l.trim() == SKILLS_BUNDLE_UNSUPPORTED)
        {
            return Ok(Transfer::Downgrade(format!(
                "{who}: rupu there predates shipped skills (no {CAP_AGENT_SKILL_BUNDLE}); upgrade \
                 rupu there"
            )));
        }
        if let Some(refusal) = self.launch_gate_refusal(&out.stdout) {
            return Err(refusal);
        }
        if !out.success {
            let msg = format!(
                "{who}: `rupu __skills missing` failed: {}",
                out.stderr.trim()
            );
            return Err(if is_ssh_transport_failure(&out.stderr) {
                HostConnectorError::Unreachable(msg)
            } else {
                HostConnectorError::Remote(0, msg)
            });
        }
        let mut lacking = Vec::new();
        for line in out.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Some(i) = refs.iter().position(|r| r == line) else {
                return Err(HostConnectorError::Remote(
                    0,
                    format!("{who}: `rupu __skills missing` named {line:?}, which was not asked"),
                ));
            };
            lacking.push(&pending[i]);
        }
        if lacking.is_empty() {
            return Ok(Transfer::Done);
        }
        let sent: Vec<_> = lacking.iter().map(|p| p.reference()).collect();
        let stream = encode_stream(
            &sent
                .iter()
                .zip(&lacking)
                .map(|(r, p)| (r, p.bytes.as_slice()))
                .collect::<Vec<_>>(),
        );
        let receive = build_remote_command(&["rupu".into(), "__skills".into(), "receive".into()]);
        let reply = self
            .exec
            .run_bytes(&receive, Some(stream))
            .await
            .map_err(|e| prefixed(map_remote_err(e), &who))?;
        let reply = String::from_utf8_lossy(&reply);
        let acked: std::collections::HashSet<&str> = reply
            .lines()
            .filter_map(|l| l.trim().strip_prefix("ok "))
            .collect();
        if let Some(r) = sent
            .iter()
            .find(|r| !acked.contains(r.content_hash.as_str()))
        {
            return Err(HostConnectorError::Remote(
                0,
                format!(
                    "{who}: `rupu __skills receive` did not confirm {}:{} ({})",
                    r.layer, r.name, r.content_hash
                ),
            ));
        }
        Ok(Transfer::Done)
    }

    /// The refusal [`LAUNCH_RUPU_NOT_FOUND`] stands for.
    fn rupu_not_found(&self) -> HostConnectorError {
        HostConnectorError::Unsupported(format!(
            "host {}: rupu was not found on the remote's PATH (`command -v rupu` failed in a \
             non-interactive ssh session); install rupu there or put it on that PATH",
            self.host_id
        ))
    }

    /// Run `rupu __message <argv>` on the remote behind its feature gate
    /// ([`message_command`]) and read what it printed: `T`, or its
    /// `{"error": …}` reply, which keeps its code's status.
    async fn message_call<T: serde::de::DeserializeOwned>(
        &self,
        argv: Vec<String>,
        expected_run: bool,
    ) -> Result<T, HostConnectorError> {
        self.helper_call(
            &message_command(&argv, expected_run),
            "__message",
            if expected_run {
                crate::node::protocol::CAP_RUN_MESSAGES_EXPECTED_RUN
            } else {
                CAP_RUN_MESSAGES
            },
            MESSAGES_UNSUPPORTED,
        )
        .await
    }

    /// Run `command` — a hidden `rupu <helper>` behind [`feature_gate`] on
    /// `feature`, which prints `marker` instead on a remote without it —
    /// and read what it printed: `T`, or its `{"error": …}` reply
    /// (`MessageErrorReply`), which keeps its code's status.
    async fn helper_call<T: serde::de::DeserializeOwned>(
        &self,
        command: &str,
        helper: &str,
        feature: &str,
        marker: &str,
    ) -> Result<T, HostConnectorError> {
        let out = self
            .exec
            .run(command)
            .await
            .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
        if printed(&out.stdout, LAUNCH_RUPU_NOT_FOUND) {
            return Err(self.rupu_not_found());
        }
        if printed(&out.stdout, marker) {
            return Err(HostConnectorError::Unsupported(format!(
                "host {}: the remote rupu predates `{feature}`; upgrade rupu there",
                self.host_id
            )));
        }
        let stdout = out.stdout.trim();
        if let Ok(reply) = serde_json::from_str::<MessageErrorReply>(stdout) {
            return Err(crate::host::messages::connector_error(reply.error, |m| {
                HostConnectorError::Remote(500, format!("host {}: {m}", self.host_id))
            }));
        }
        if out.success {
            return serde_json::from_str(stdout).map_err(|e| {
                HostConnectorError::Remote(0, format!("parse `rupu {helper}` output: {e}"))
            });
        }
        let stderr = out.stderr.trim();
        if is_ssh_transport_failure(stderr) {
            return Err(HostConnectorError::Unreachable(stderr.to_string()));
        }
        Err(HostConnectorError::Remote(
            0,
            format!("`rupu {helper}` failed on host {}: {stderr}", self.host_id),
        ))
    }

    /// `argv`'s precheck [`LAUNCH_GATES`] with nothing to run: prints a
    /// marker exactly when the launch's own gate would refuse. `None` when
    /// the launch needs none of them.
    fn launch_gate_command(argv: &RunArgv) -> Option<String> {
        let gates: Vec<(&str, &str)> = launch_gates(argv)
            .filter(|g| g.precheck)
            .map(|g| (g.feature, g.marker))
            .collect();
        (!gates.is_empty()).then(|| feature_gate(&gates, ":"))
    }

    /// The refusal a launch-gate marker in `stdout` stands for.
    fn launch_gate_refusal(&self, stdout: &str) -> Option<HostConnectorError> {
        if printed(stdout, LAUNCH_RUPU_NOT_FOUND) {
            return Some(self.rupu_not_found());
        }
        LAUNCH_GATES
            .iter()
            .find(|g| printed(stdout, g.marker))
            .map(|g| {
                HostConnectorError::Unsupported(format!(
                    "host {} runs a rupu without {}; upgrade rupu there",
                    self.host_id, g.refusal
                ))
            })
    }

    fn detach_launch_with(
        run_id: &str,
        working_dir: Option<&str>,
        fragment: impl FnOnce(&str) -> String,
    ) -> Result<String, HostConnectorError> {
        if !is_safe_run_id(run_id) {
            return Err(HostConnectorError::Invalid(format!(
                "refusing to launch: run id {run_id:?} is not [A-Za-z0-9_]"
            )));
        }
        let dir = remote_run_dir(run_id);
        let log = remote_launch_log(run_id);
        let mut cmd = format!("mkdir -p {dir} && (umask 077; : > {log}) && ");
        if let Some(wd) = working_dir {
            cmd.push_str(&format!("cd {} && ", shell_escape(wd)));
        }
        cmd.push_str(&format!("({})", fragment(&format!("2>>{log}"))));
        Ok(cmd)
    }

    /// Spawn a background tokio task that tails the JSONL artifact files
    /// for `run_id` on the remote host — plus the run's agent transcript,
    /// which lives in a different directory (`$HOME/.rupu/transcripts/`) —
    /// and feeds each line to [`NodeMirror::append`].
    ///
    /// `tail -n +1 -F` emits `==> <path> <==` headers when switching files;
    /// [`parse_tail_marker`] extracts the path, which determines which
    /// [`ArtifactFile`] variant subsequent lines belong to.
    ///
    /// # Termination
    ///
    /// `tail -F` **never exits on its own** — when the remote run finishes, the
    /// artifact files stop growing but `tail` keeps watching.  The pump therefore
    /// uses a `biased` `tokio::select!` over two arms (lines first):
    ///
    /// 1. **Line arm** — routes artifact lines as before; on stream-end/error
    ///    (e.g. SSH connection dropped) breaks and falls through to a best-effort
    ///    cat.
    /// 2. **Interval arm** — fires every [`PUMP_POLL_INTERVAL`] (first tick is
    ///    immediate).  Reads the remote `run.json` and calls
    ///    [`NodeMirror::finish`] when a terminal status is detected.  Dropping
    ///    `stream` at that point triggers `kill_on_drop` on the `ssh` child,
    ///    killing the remote `tail` process and freeing all resources.
    ///
    /// If the stream ends before a terminal status is observed (SSH drop, etc.),
    /// a final `cat run.json` is attempted.  If the status is still non-terminal
    /// (or unreadable), the run is finished as `"failed"` so it is never stuck
    /// in `Running` indefinitely.
    fn spawn_tail_pump(&self, run_id: String) {
        // Every remote command below interpolates `run_id` UNQUOTED (so `$HOME`
        // expands remotely): the id must be shell-safe, whatever the caller
        // did. The launch paths mint or validate theirs; this is the single
        // check that covers all of the pump's commands (tail, run.json cat,
        // transcript cat, usage and coverage catch-ups) should one ever not.
        // Nothing is spawned for an unsafe id; the mirror run (if one exists)
        // is finished as failed so it is not left `Running` with no pump.
        if !is_safe_run_id(&run_id) {
            tracing::error!(
                run_id = %run_id,
                host_id = %self.host_id,
                "refusing to spawn a tail pump for an unsafe run id"
            );
            // This fn is sync, so the finish runs on a task of its own (the
            // runtime is guaranteed: the pump below is spawned on it too).
            let (mirror, host_id) = (Arc::clone(&self.mirror), self.host_id.clone());
            tokio::spawn(async move {
                let _ = mirror.finish(&run_id, &host_id, "failed").await;
            });
            return;
        }
        let exec = Arc::clone(&self.exec);
        let mirror = Arc::clone(&self.mirror);
        // The pump's terminal pull needs to know which cache files a viewer is
        // currently tailing, so it can rewrite those in place instead of
        // renaming a fresh file over the inode the feed holds open.
        let lazy = Arc::clone(&self.lazy);
        let host_id = self.host_id.clone();

        // $HOME must expand on the remote shell — build as raw command strings
        // rather than through build_remote_command / shell_escape. Single-quoting
        // every token (as build_remote_command does) would prevent $HOME from
        // expanding, producing a literal path that never exists on the remote.
        // run_id contains only [A-Za-z0-9_] (checked at the top of this
        // function), so unquoted concatenation is safe. That invariant covers
        // ALL SIX tailed paths
        // and both cat commands below: run_id is their only variable component.
        //
        // The last path is the run's agent transcript, which lives OUTSIDE
        // the run directory (`transcripts/<run_id>.jsonl`, not
        // `runs/<run_id>/…`) — a placed agent run's only real content. It
        // doesn't exist for workflow runs (and doesn't exist yet at spawn
        // time even for agent runs); `tail -F` tolerates a missing path and
        // picks the file up from byte zero when it appears, so the other
        // artifacts mirror regardless.
        let tail_cmd = format!(
            "tail -n +1 -F \
             $HOME/.rupu/runs/{run_id}/events.jsonl \
             $HOME/.rupu/runs/{run_id}/step_results.jsonl \
             $HOME/.rupu/runs/{run_id}/unit_checkpoints.jsonl \
             $HOME/.rupu/runs/{run_id}/usage.jsonl \
             $HOME/.rupu/runs/{run_id}/coverage.jsonl \
             $HOME/.rupu/transcripts/{run_id}.jsonl"
        );
        let cat_cmd = format!("cat $HOME/.rupu/runs/{run_id}/run.json");
        let cat_transcript_cmd = format!("cat $HOME/.rupu/transcripts/{run_id}.jsonl");
        // The run's `netflow.jsonl` is deliberately NOT tailed: nothing reads
        // it before the run ends, so the terminal ledger pull
        // (`pump_catch_up_ledgers`) fetches it whole instead (spec
        // 2026-10-14 §N2).
        //
        // `==> <path> <==` suffix that identifies the transcript among the
        // tailed files. The directory component makes mis-attribution
        // impossible: none of the `runs/<run_id>/*.jsonl` artifacts can end
        // with `transcripts/<run_id>.jsonl`, and the transcript can't end
        // with `events.jsonl` / `step_results.jsonl` / `unit_checkpoints.jsonl` /
        // `usage.jsonl` / `coverage.jsonl`.
        let transcript_suffix = format!("transcripts/{run_id}.jsonl");

        // Register the dispatcher-facing handle BEFORE spawning, so a caller
        // that observes terminal via its own `get_run` immediately after
        // `launch_*` returns can never miss the pump.
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let nudge = Arc::new(tokio::sync::Notify::new());
        self.pumps.lock().unwrap().insert(
            run_id.clone(),
            PumpHandle {
                done: done_rx,
                nudge: Arc::clone(&nudge),
            },
        );
        let pumps = Arc::clone(&self.pumps);

        tokio::spawn(async move {
            // The pump proper runs in an inner block so EVERY exit path —
            // including the fallback's early `return` — falls through to the
            // completion signal below. That signal is what lets a short-lived
            // dispatching process (`rupu workflow run` exits the moment the
            // workflow completes) join the terminal work instead of killing
            // this task mid-`cat` and leaving a silently truncated transcript.
            let pump = async {
                let mut current: Option<ArtifactFile> = None;
                // Set to true when the interval-poll arm observes a terminal status
                // and calls mirror.finish.  Used below to skip the fallback cat.
                let mut terminal_seen = false;
                // Set to true the first time the host shows ANY sign that this
                // run exists: a `==>` header from `tail` (the file is there) —
                // except the coverage stream's, which a launch that died before
                // doing anything else already leaves behind — or a readable
                // `run.json`, or an `Alive` probe. Until then the pump is
                // bounded by PUMP_STARTUP_DEADLINE — see that constant for why
                // a pump with no such bound spins forever on a launch that died.
                let mut run_seen_on_host = false;
                let pump_started = tokio::time::Instant::now();
                // Set once the transcript's first `==>` header is seen. `tail -n +1`
                // replays the file from byte zero, so the FIRST header (the initial
                // full replay) truncates the mirrored copy — a respawned pump then
                // overwrites instead of appending a duplicate copy. Later headers
                // are ordinary file switches carrying only new lines: no truncate.
                let mut transcript_replayed = false;

                if let Ok(mut stream) = exec.spawn_lines(&tail_cmd) {
                    let mut interval = tokio::time::interval(PUMP_POLL_INTERVAL);
                    // First tick fires immediately per tokio docs; subsequent ticks
                    // fire every PUMP_POLL_INTERVAL.
                    loop {
                        // `biased`: a line already buffered always runs before
                        // the interval/nudge probe. Mirroring a line awaits the
                        // blocking pool, so with a random pick a terminal probe
                        // could win between two ready lines and drop the rest
                        // with the stream — and events, step results and unit
                        // checkpoints have no terminal catch-up to restore them.
                        // The probes still run whenever the stream is waiting
                        // on the host.
                        tokio::select! {
                            biased;
                            maybe_line = stream.next() => {
                                match maybe_line {
                                    Some(Ok(line)) => {
                                        if let Some(path) = parse_tail_marker(&line) {
                                            // A `==>` header means `tail` actually
                                            // OPENED one of the run's artifact files,
                                            // so the run exists on the host. (stderr
                                            // is /dev/null, so an unopenable path
                                            // produces no line at all.)
                                            //
                                            // EXCEPT the coverage stream: `rupu run`
                                            // writes its begin line before the provider
                                            // pre-flight and credential resolution, so a
                                            // launch that died right there leaves a
                                            // `coverage.jsonl` and nothing else. Its
                                            // header is not a sign of life (same reason
                                            // the run dir and `launch.log` are not
                                            // start evidence), or the startup deadline
                                            // would never fire for it. Its lines are
                                            // still mirrored below.
                                            if !path.ends_with("coverage.jsonl") {
                                                run_seen_on_host = true;
                                            }
                                            // Route subsequent lines based on filename
                                            // suffix — the expanded absolute path from
                                            // `tail` still ends with the same basename.
                                            current = if path.ends_with("events.jsonl") {
                                                Some(ArtifactFile::Events)
                                            } else if path.ends_with("step_results.jsonl") {
                                                Some(ArtifactFile::StepResults)
                                            } else if path.ends_with("unit_checkpoints.jsonl") {
                                                Some(ArtifactFile::UnitCheckpoints)
                                            } else if path.ends_with("usage.jsonl") {
                                                // Tailed ledger lines are only ever
                                                // APPENDED here — no truncate on the
                                                // first header, unlike the transcript.
                                                // `tail -n +1` replays the file from
                                                // byte zero after a reconnect,
                                                // re-appending lines already mirrored;
                                                // that is harmless because the CP's
                                                // usage fold dedups rows by their ULID
                                                // `id`. The one rewrite is the terminal
                                                // pull, which REPLACES the whole file
                                                // with the remote's (see
                                                // `pump_catch_up_ledgers`).
                                                Some(ArtifactFile::Usage)
                                            } else if path.ends_with("coverage.jsonl") {
                                                Some(ArtifactFile::Coverage)
                                            } else if path.ends_with(&transcript_suffix) {
                                                if !transcript_replayed {
                                                    transcript_replayed = true;
                                                    // First header = full replay from
                                                    // byte zero — start from a clean
                                                    // mirrored copy (see the flag's
                                                    // declaration).
                                                    let _ = mirror
                                                        .reset_transcript(&run_id, &host_id)
                                                        .await;
                                                    let _ = mirror
                                                        .note_transcript_started(&run_id, &host_id)
                                                        .await;
                                                }
                                                Some(ArtifactFile::Transcript)
                                            } else {
                                                None
                                            };
                                            continue;
                                        }
                                        if line.trim().is_empty() {
                                            continue;
                                        }
                                        if let Some(file) = &current {
                                            let _ = mirror
                                                .append(&run_id, &host_id, file.clone(), &line)
                                                .await;
                                        }
                                    }
                                    // Stream ended or errored (SSH connection dropped,
                                    // remote process exited, etc.).  Break out and do
                                    // a best-effort final cat below.
                                    _ => break,
                                }
                            }
                            _ = interval.tick() => {
                                match pump_finalize_if_terminal(
                                    exec.as_ref(), &mirror, &lazy, &run_id, &host_id,
                                    &cat_cmd, &cat_transcript_cmd,
                                ).await {
                                    PumpProbe::Finalized => {
                                        terminal_seen = true;
                                        break;
                                        // Dropping `stream` below kills the ssh child
                                        // via kill_on_drop.
                                    }
                                    PumpProbe::Alive => run_seen_on_host = true,
                                    PumpProbe::Absent => {}
                                }
                                // Neither passive signal has shown this run and
                                // the startup deadline has passed. That is NOT yet
                                // proof the launch died: for an agent run `run.json`
                                // only appears when the agent finishes, and the
                                // `==>` header only appears if the transcript landed
                                // at the one $HOME path this pump tails. Ask the
                                // host directly before abandoning a run that may be
                                // working perfectly well.
                                if !run_seen_on_host
                                    && pump_started.elapsed() >= PUMP_STARTUP_DEADLINE
                                {
                                    match probe_run_start_evidence(exec.as_ref(), &run_id).await {
                                        RunStartEvidence::Started => {
                                            // It started. From here the pump is
                                            // bounded by PUMP_MAX_WALL, not by a
                                            // startup timer.
                                            tracing::debug!(
                                                host_id = %host_id,
                                                run_id = %run_id,
                                                "tail pump has not seen this run's \
                                                 artifacts, but the host reports it \
                                                 started; keeping the mirror open"
                                            );
                                            run_seen_on_host = true;
                                        }
                                        evidence => {
                                            // NoTrace: the launch died before doing
                                            // anything. Unknown: no probe reached the
                                            // host, so we are no better informed than
                                            // before and keep the old bound rather
                                            // than hold the session open on a guess.
                                            // Either way, break to the fallback below,
                                            // which finishes the run as failed;
                                            // dropping `stream` kills the ssh child
                                            // and the remote `tail` with it.
                                            tracing::warn!(
                                                host_id = %host_id,
                                                run_id = %run_id,
                                                deadline_secs = PUMP_STARTUP_DEADLINE.as_secs(),
                                                ?evidence,
                                                "tail pump never saw this run on the \
                                                 host within the startup deadline and \
                                                 the host shows no sign it started; \
                                                 abandoning the mirror so the ssh \
                                                 session and remote tail are not held \
                                                 open indefinitely"
                                            );
                                            break;
                                        }
                                    }
                                }
                                // Backstop for a run that DID start and was then
                                // killed without writing a terminal run.json: no
                                // arm of this loop can ever fire for it either.
                                if pump_started.elapsed() >= PUMP_MAX_WALL {
                                    tracing::warn!(
                                        host_id = %host_id,
                                        run_id = %run_id,
                                        wall_secs = PUMP_MAX_WALL.as_secs(),
                                        "tail pump reached its wall-clock cap without \
                                         ever observing a terminal run.json; \
                                         abandoning the mirror"
                                    );
                                    break;
                                }
                            }
                            _ = nudge.notified() => {
                                // A dispatcher already observed terminal through
                                // its own `get_run` poll and is waiting on us:
                                // probe now rather than at the next interval tick.
                                match pump_finalize_if_terminal(
                                    exec.as_ref(), &mirror, &lazy, &run_id, &host_id,
                                    &cat_cmd, &cat_transcript_cmd,
                                ).await {
                                    PumpProbe::Finalized => {
                                        terminal_seen = true;
                                        break;
                                    }
                                    PumpProbe::Alive => run_seen_on_host = true,
                                    PumpProbe::Absent => {}
                                }
                            }
                        }
                    }
                    // `stream` drops here → SshLineStream::_child drops →
                    // kill_on_drop kills the remote `tail` process.
                }

                // If the stream ended before we detected a terminal status (SSH
                // drop, spawn failure, etc.), do a best-effort final cat + finish
                // so the run is never stuck in Running.
                if !terminal_seen {
                    // Ordering matches the happy path (`pump_finalize_if_terminal`):
                    // replace the usage ledger with the remote's FIRST, then
                    // mirror the final `run.json`, then catch the transcript up,
                    // then pull the step transcripts, then finish. The ledger
                    // leads so a reader never sees a terminal record beside the
                    // tailed ledger (the usage fold seals on that); the record
                    // leads the transcript work, which left it stale for the
                    // whole (possibly slow) pull.
                    //
                    // Use the observed status only if it is terminal; a
                    // non-terminal status (e.g. "running") would be wrong to
                    // persist as final since the executor may still be alive.
                    // Finish as "failed" in that case — and when the cat fails
                    // outright — so the run is never stuck in Running.
                    let record = match exec.run(&cat_cmd).await {
                        Ok(out) if out.success && !out.stdout.trim().is_empty() => {
                            Some(out.stdout.trim().to_string())
                        }
                        _ => None,
                    };
                    let terminal_status = record
                        .as_deref()
                        .and_then(|r| serde_json::from_str::<serde_json::Value>(r).ok())
                        .and_then(|rec| {
                            rec.get("status")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        })
                        .filter(|s| is_terminal_status(s));
                    // Same authoritative ledger pull as the terminal arm: rows
                    // still buffered in the dead stream are gone, so replace the
                    // mirrored ledgers with the remote's while we can reach it.
                    // The coverage and netflow copies are complete only when the
                    // host's record is terminal; otherwise the run may still be
                    // writing them (the netflow copy is then marked partial,
                    // which `finish` lands as such).
                    pump_catch_up_ledgers(
                        exec.as_ref(),
                        &mirror,
                        &run_id,
                        &host_id,
                        terminal_status.is_some(),
                    )
                    .await;
                    if let Some(trimmed) = &record {
                        let _ = mirror
                            .append(&run_id, &host_id, ArtifactFile::RunJson, trimmed)
                            .await;
                    }
                    let finish_status = terminal_status.unwrap_or_else(|| "failed".to_string());
                    // Same terminal transcript catch-up as the interval arm above:
                    // the stream ended without a clean terminal detection, so any
                    // buffered-but-undelivered transcript lines are gone. Replace
                    // the mirrored copy with the remote's full content while we
                    // can still reach the host. Best-effort, like the run.json cat.
                    pump_catch_up_transcript(
                        exec.as_ref(),
                        &mirror,
                        &run_id,
                        &host_id,
                        &cat_transcript_cmd,
                    )
                    .await;
                    // The host is still reachable here too — pull every
                    // recorded step transcript before finishing the run.
                    pump_pull_step_transcripts(exec.as_ref(), &mirror, &lazy, &run_id, &host_id)
                        .await;
                    let _ = mirror.finish(&run_id, &host_id, &finish_status).await;
                }
            };
            pump.await;
            // Terminal work is on disk. Deregister first, then signal: an
            // awaiter that cloned the handle earlier gets the flip; one that
            // looks up afterwards finds no entry, which means "already done".
            pumps.lock().unwrap().remove(&run_id);
            let _ = done_tx.send(true);
        });
    }

    /// Issue a one-shot `rupu workflow <tail...>` command on the remote host.
    ///
    /// Used by [`cancel_run`], [`approve_run`], [`reject_run`], and the
    /// run archive/restore/delete overrides.
    async fn remote_workflow(&self, tail: &[&str]) -> Result<(), HostConnectorError> {
        // Every caller mutates the remote: drop listings on return (spec §7.2).
        let _clear = self.listings.clear_on_drop();
        let mut argv: Vec<String> = vec!["rupu".into(), "workflow".into()];
        argv.extend(tail.iter().map(|s| s.to_string()));
        let cmd = build_remote_command(&argv);
        let out = self
            .exec
            .run(&cmd)
            .await
            .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
        if !out.success {
            return Err(classify_remote_cli_failure(&out.stderr));
        }
        Ok(())
    }

    /// Issue a one-shot `rupu session <tail...>` command on the remote host.
    /// The `rupu workflow`-prefixed sibling of [`remote_workflow`]; used by
    /// the session archive/restore/delete overrides.
    async fn remote_session(&self, tail: &[&str]) -> Result<(), HostConnectorError> {
        let _clear = self.listings.clear_on_drop();
        let mut argv: Vec<String> = vec!["rupu".into(), "session".into()];
        argv.extend(tail.iter().map(|s| s.to_string()));
        let cmd = build_remote_command(&argv);
        let out = self
            .exec
            .run(&cmd)
            .await
            .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
        if !out.success {
            return Err(classify_remote_cli_failure(&out.stderr));
        }
        Ok(())
    }

    /// Issue a one-shot `rupu transcript <tail...>` command on the remote
    /// host. The `rupu session`-prefixed sibling of [`remote_session`]; used
    /// by the transcript archive/delete overrides.
    async fn remote_transcript(&self, tail: &[&str]) -> Result<(), HostConnectorError> {
        // Archive/delete change what the cached `transcript list` returns.
        let _clear = self.listings.clear_on_drop();
        let mut argv: Vec<String> = vec!["rupu".into(), "transcript".into()];
        argv.extend(tail.iter().map(|s| s.to_string()));
        let cmd = build_remote_command(&argv);
        let out = self
            .exec
            .run(&cmd)
            .await
            .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
        if !out.success {
            return Err(classify_remote_cli_failure(&out.stderr));
        }
        Ok(())
    }

    /// Run a one-shot `rupu <argv...>` over ssh and return the parsed JSON
    /// value of the CLI's `--format json` report. Shared command-building +
    /// error-mapping for [`remote_json_rows`](Self::remote_json_rows)
    /// (extracts `.rows`) and [`remote_json_item`](Self::remote_json_item)
    /// (extracts `.item`).
    async fn remote_json(&self, argv: &[&str]) -> Result<serde_json::Value, HostConnectorError> {
        exec_rupu_json(
            Arc::clone(&self.exec),
            argv.iter().map(|s| s.to_string()).collect(),
            ExecMode::ToCompletion,
        )
        .await
    }

    /// [`remote_json_rows`](Self::remote_json_rows) through [`Self::listings`]:
    /// one remote run per argv per [`crate::host::listing_cache::LISTING_TTL`],
    /// shared by every concurrent caller. The remote command runs through
    /// [`RemoteExec::run_cancellable`], so when the cache abandons a fetch at
    /// [`crate::host::listing_cache::LISTING_MAX_INFLIGHT`] the `ssh` child is
    /// killed rather than left running.
    async fn cached_rows(
        &self,
        argv: &[&str],
    ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let key = argv.join("\u{1f}");
        let exec = Arc::clone(&self.exec);
        let rows = self
            .listings
            .get(&key, move || async move {
                exec_rupu_json(exec, argv, ExecMode::Cancellable)
                    .await
                    .map(|v| json_rows(&v))
            })
            .await?;
        Ok(rows.as_ref().clone())
    }

    /// The remote's `rupu run list` rows ([`run_list_command`]), through the
    /// listing cache — `list_runs` and `dashboard_summary` share one fetch.
    async fn cached_run_list(&self) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let key = RUN_LIST_ARGV.join("\u{1f}");
        let exec = Arc::clone(&self.exec);
        let rows = self
            .listings
            .get(&key, move || async move {
                exec_json(
                    exec,
                    run_list_command(),
                    RUN_LIST_ARGV.join(" "),
                    ExecMode::Cancellable,
                )
                .await
                .map(|v| json_rows(&v))
            })
            .await?;
        Ok(rows.as_ref().clone())
    }

    /// Run a one-shot `rupu <argv...>` over ssh and return the `rows` array of
    /// the CLI's `--format json` report. Used by the list-view connectors.
    async fn remote_json_rows(
        &self,
        argv: &[&str],
    ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        Ok(json_rows(&self.remote_json(argv).await?))
    }

    /// Whether a failed remote CLI call means "that session does not exist"
    /// as opposed to "this host could not answer".
    ///
    /// The distinction decides a 404 vs a 500, so it must key on what the
    /// commands actually print. `rupu session show` and `rupu session
    /// usage-timeline` both resolve through `session.rs`'s `read_session`,
    /// which bails with "unknown session: <id>" — NOT "not found", which is
    /// `run show`'s phrasing. Both spellings are matched so either
    /// command's wording works, and the id must appear too: a generic
    /// failure that happens to contain the phrase is not a statement about
    /// THIS session.
    fn says_session_absent(message: &str, id: &str) -> bool {
        let lower = message.to_lowercase();
        (lower.contains("unknown session") || lower.contains("not found")) && message.contains(id)
    }

    /// The useful half of a failed `remote_json` call: a remote rupu that
    /// ran and exited nonzero is `Remote(0, stderr)` ([`nonzero_exit`]),
    /// whose Display prefixes "remote error 0:" — report what it actually
    /// said (an out-of-date `rupu` printing "unrecognized subcommand").
    fn remote_failure_detail(e: &HostConnectorError) -> String {
        match e {
            HostConnectorError::Remote(0, m) => m.trim().to_string(),
            other => other.to_string(),
        }
    }

    /// The error a failed per-host read stands for, once the remote has NOT
    /// said the entity is absent (that is the caller's `NotFound`). A host
    /// that is down passes through as `Unreachable` (a 502, shown offline).
    /// Everything else — an old rupu without `rupu <command>`, a malformed
    /// reply — is `Unsupported`: "the host cannot report", never "the entity
    /// is absent", which would render an empty page as truth.
    fn cannot_report(&self, command: &str, e: HostConnectorError) -> HostConnectorError {
        if let HostConnectorError::Unreachable(_) = e {
            return e;
        }
        tracing::warn!(
            host_id = %self.host_id,
            error = %e,
            "remote `rupu {command}` failed; host may predate it"
        );
        HostConnectorError::Unsupported(format!(
            "remote host {} does not support `rupu {command}`: {}",
            self.host_id,
            Self::remote_failure_detail(&e)
        ))
    }

    /// Fetch one session's `session show` report `item` over ssh.
    ///
    /// A remote that explicitly says the session is absent maps to
    /// `NotFound`; everything else is [`cannot_report`](Self::cannot_report)
    /// (a down host stays unreachable, an old or malformed one is
    /// `Unsupported`). Same rule as [`get_run`](Self::get_run).
    async fn session_show_item(&self, id: &str) -> Result<serde_json::Value, HostConnectorError> {
        match self
            .remote_json_item(&["--format", "json", "session", "show", id])
            .await
        {
            Ok(v) => Ok(v),
            Err(e) => {
                if Self::says_session_absent(&e.to_string(), id) {
                    return Err(HostConnectorError::NotFound(id.to_string()));
                }
                Err(self.cannot_report("session show --format json", e))
            }
        }
    }

    /// Run a one-shot `rupu <argv...>` over ssh and return the `item` object
    /// of the CLI's `--format json` report. Used by [`get_run`](Self::get_run).
    async fn remote_json_item(
        &self,
        argv: &[&str],
    ) -> Result<serde_json::Value, HostConnectorError> {
        let parsed = self.remote_json(argv).await?;
        parsed.get("item").cloned().ok_or_else(|| {
            HostConnectorError::Remote(0, format!("rupu {} output missing `item`", argv.join(" ")))
        })
    }
}

#[async_trait::async_trait]
impl HostConnector for SshHostConnector {
    fn managed_execution_is_external(&self) -> bool {
        true
    }

    async fn info(&self) -> Result<HostInfo, HostConnectorError> {
        // Reachability: can we execute anything over ssh? (`true` exits 0; ssh
        // itself exits nonzero on a connection failure.)
        let probe = build_remote_command(&["true".to_string()]);
        let reachable = matches!(self.exec.run(&probe).await, Ok(o) if o.success);
        // Version: best-effort `rupu --version` (prints e.g. "rupu 0.35.2",
        // or "rupu 0.77.0-beta.13 (beta)" on a beta build), taking the first
        // whitespace-separated token that starts with an ASCII digit — the
        // trailing token would instead grab the "(beta)" suffix on a beta
        // build. Only attempted when reachable.
        let version = if reachable {
            let vc = build_remote_command(&["rupu".to_string(), "--version".to_string()]);
            match self.exec.run(&vc).await {
                Ok(o) if o.success => o
                    .stdout
                    .split_whitespace()
                    .find(|s| s.starts_with(|c: char| c.is_ascii_digit()))
                    .map(str::to_string),
                _ => None,
            }
        } else {
            None
        };
        Ok(HostInfo {
            reachable,
            version,
            capabilities: HostCapabilities::default(),
        })
    }

    async fn launch_run(&self, req: LaunchRequest) -> Result<String, HostConnectorError> {
        let _clear = self.listings.clear_on_drop();
        let run_id = format!("run_{}", Ulid::new());

        let spec = RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: RunSpecKind::Workflow,
            name: req.workflow.clone(),
            inputs: req.inputs.clone(),
            prompt: None,
            mode: req.mode.clone(),
            target: req.target.clone(),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };

        // Build the remote command BEFORE creating the mirror run: a refused
        // build (see `detach_launch`) must not leave a Running mirror record
        // with no executor behind it.
        let argv = RunArgv::Workflow(
            req.workflow_run(&run_id)
                .map_err(HostConnectorError::Invalid)?,
        );
        let detached = Self::detach_launch_argv(&argv, &run_id, req.working_dir.as_deref())?;

        self.mirror
            .create_run(&run_id, &self.host_id, &spec)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))?;

        let out = match self.exec.run(&detached).await {
            Ok(o) => o,
            Err(e) => {
                // Spawn error (e.g. ssh binary not found): mirror run would
                // be stuck Running with no executor — clean it up now.
                let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
                return Err(HostConnectorError::Unreachable(e.to_string()));
            }
        };

        if !out.success {
            // Best-effort cleanup: mark the mirror run failed so it doesn't
            // stay stuck in Running with no executor attached.
            let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
            return Err(HostConnectorError::Unreachable(out.stderr));
        }

        self.spawn_tail_pump(run_id.clone());
        Ok(run_id)
    }

    async fn launch_agent(&self, req: AgentLaunchRequest) -> Result<String, HostConnectorError> {
        let _clear = self.listings.clear_on_drop();
        // A coordinator dispatching a placed unit already minted this run's
        // id (see `UnitDispatch::run_id`) so it can know the child run's
        // mirrored transcript path before dispatch — validate it BEFORE
        // touching `detach_launch_argv` (nothing shells for a bad id) and
        // before `create_run` (no mirror record left behind). `None` ⇒ this
        // connector mints one, as before.
        let run_id = req.run_id_or_mint().map_err(HostConnectorError::Invalid)?;
        let argv = RunArgv::Agent(
            req.agent_run(&run_id)
                .map_err(HostConnectorError::Invalid)?,
        );

        let spec = RunSpec {
            skill_bundle: None,
            messaging: req.messaging.clone(),
            kind: RunSpecKind::Agent,
            name: req.agent.clone(),
            inputs: std::collections::BTreeMap::new(),
            prompt: req.prompt.clone(),
            mode: req.mode.clone(),
            target: req.target.clone(),
            findings_profile: req.findings_profile,
            engagement_profiles: req.engagement_profiles.clone(),
            skills: req.skills.clone(),
            preload_skills: req.preload_skills.clone(),
            codename: None,
        };

        // Build the remote command BEFORE creating the mirror run — see
        // `launch_run`.
        let detached = Self::detach_launch_argv(&argv, &run_id, req.working_dir.as_deref())?;

        // A remote that can't take the skills or the messaging flags
        // refuses before the mirror run exists, as the other transports do:
        // one extra command, only for a launch carrying any.
        if let Some(gate) = Self::launch_gate_command(&argv) {
            let out = self
                .exec
                .run(&gate)
                .await
                .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
            if !out.success {
                return Err(HostConnectorError::Unreachable(out.stderr));
            }
            if let Some(refusal) = self.launch_gate_refusal(&out.stdout) {
                return Err(refusal);
            }
        }

        self.mirror
            .create_run(&run_id, &self.host_id, &spec)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))?;

        let out = match self.exec.run(&detached).await {
            Ok(o) => o,
            Err(e) => {
                // Spawn error: mirror run would be stuck Running — clean up.
                let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
                return Err(HostConnectorError::Unreachable(e.to_string()));
            }
        };

        if !out.success {
            let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
            return Err(HostConnectorError::Unreachable(out.stderr));
        }
        if let Some(refusal) = self.launch_gate_refusal(&out.stdout) {
            let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
            return Err(refusal);
        }
        if out.stdout.lines().any(|l| l.trim() == LAUNCH_CODENAME_ENV) {
            tracing::info!(
                host = %self.host_id,
                run_id = %run_id,
                "the remote rupu predates --codename; the codename was passed as RUPU_CODENAME"
            );
        }

        self.spawn_tail_pump(run_id.clone());
        Ok(run_id)
    }

    async fn ship_skills(&self, bundle: &SkillBundle) -> Result<ShipOutcome, HostConnectorError> {
        let who = format!("host {}", self.host_id);
        ship_through(&self.ship_memo, bundle, &who, |pending| {
            self.ship_pending(pending)
        })
        .await
    }

    async fn start_session(&self, _req: SessionStartRequest) -> Result<String, HostConnectorError> {
        let _clear = self.listings.clear_on_drop();
        Err(HostConnectorError::Invalid(
            "sessions not supported over ssh (slice 2c)".into(),
        ))
    }

    async fn send_session_turn(
        &self,
        _req: SendMessageRequest,
    ) -> Result<String, HostConnectorError> {
        let _clear = self.listings.clear_on_drop();
        Err(HostConnectorError::Invalid(
            "sessions not supported over ssh (slice 2c)".into(),
        ))
    }

    /// List runs by shelling the remote CLI.
    ///
    /// Was: `mirror_list_runs`. The mirror is populated only by
    /// `spawn_tail_pump`, which runs solely on the launch path — so runs
    /// started directly on the box, or launched by a PREVIOUS `cp serve`
    /// process, were permanently invisible. Enumerating via the CLI is the
    /// same pattern `list_sessions` / `list_autoflow_runs` / `list_agent_runs`
    /// already use.
    ///
    /// Returns `remote_json_rows`' rows **verbatim** — no reshaping mapper.
    /// `rupu run list` (Task 1) emits `rupu_cp::api::runs::RunListRow` JSON
    /// directly, which is exactly the wire shape `/api/runs` needs (`id`,
    /// `usage`, `turns`, `duration_ms`, …). A hand-written mapper here
    /// previously (`run_list_row_to_wire`) dropped `usage`/`turns`/
    /// `duration_ms` — fields the web UI reads unguarded — which crashed the
    /// whole runs list for any host with a visible SSH run. Do not
    /// reintroduce one; see `RunListRow`'s doc comment.
    ///
    /// `stream_run_events` still reads the mirror, deliberately: tailing a
    /// known path on a live run is a different problem from enumerating.
    ///
    /// Errors split on WHO failed. An ssh transport failure (host down,
    /// connection dropped; see [`is_ssh_transport_failure`]) passes through
    /// as [`HostConnectorError::Unreachable`], which the web renders as
    /// offline. A failure in the remote rupu itself (an old rupu with no
    /// `run list`) maps to [`HostConnectorError::Unsupported`] ("needs a
    /// newer rupu").
    async fn list_runs(
        &self,
        params: RunListQuery,
    ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let rows = match self.cached_run_list().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    host_id = %self.host_id,
                    error = %e,
                    "list_runs: remote `rupu run list` failed"
                );
                return Err(run_list_failure(&self.host_id, e));
            }
        };

        let mut out: Vec<serde_json::Value> = rows
            .into_iter()
            .filter(|r| match params.kind {
                RunKind::All => true,
                // Workflow-only means manual-triggered only, mirroring
                // query_run_rows' `event.is_none() && source_wake_id.is_none()`.
                RunKind::Workflow => r["trigger"] == "manual",
            })
            .filter(|r| match params.lifecycle.as_deref() {
                None => true,
                Some("active") => !matches!(
                    r["status"].as_str().unwrap_or(""),
                    "completed" | "failed" | "rejected" | "cancelled"
                ),
                Some("completed") => r["status"] == "completed",
                Some("failed") => r["status"] == "failed",
                Some(_) => true,
            })
            .collect();

        // The CLI already sorts newest-first, but re-sort so this is correct
        // regardless of remote CLI version.
        out.sort_by(|a, b| {
            let ta = a["started_at"].as_str().unwrap_or("");
            let tb = b["started_at"].as_str().unwrap_or("");
            tb.cmp(ta)
        });

        Ok(out
            .into_iter()
            .skip(params.offset)
            .take(params.limit)
            .collect())
    }

    /// Fetch one run by shelling the remote CLI.
    ///
    /// Was: `mirror_get_run`, which only saw runs THIS process launched — so
    /// after the `list_runs` fix (above) the list would show runs whose
    /// detail 404'd against the (still-empty, for a directly-started run)
    /// mirror. The list and the detail must agree.
    ///
    /// Error mapping is a two-way rule, and BOTH directions matter: *a thing
    /// that cannot report is not a thing that is absent.*
    ///
    /// - A remote that cannot even parse `run show` (old rupu, no such
    ///   subcommand) must never be reported as `NotFound` — that would
    ///   silently hide a run that genuinely exists on that host behind a
    ///   "no such run" message. This is the same failure mode `list_runs`
    ///   guards against. Old-host stderr looks like our own format-gate
    ///   rejecting the flag before the subcommand even runs, e.g.:
    ///     `run does not support `--format json` (supported: `table`)`
    ///   (from `output::formats::ensure_supported`, not clap — a message we
    ///   control) — or, on hosts old enough to lack `run show` entirely, a
    ///   "launch an agent named show" parse failure. Either way: `Unsupported`.
    /// - Conversely, a remote that DID run `run show` and explicitly told us
    ///   the run doesn't exist must not be flattened into "this host cannot
    ///   report runs" — that hides a real 404 behind a capability complaint.
    ///   Current-rupu not-found stderr looks like:
    ///     `[error] run run_DOESNOTEXIST: run `run_DOESNOTEXIST` not found`
    ///   Map that to `NotFound`.
    ///
    /// The two are told apart by sniffing the failure's message for
    /// `"not found"` (case-insensitive) *and* the run id itself — both must
    /// appear, so a message about some unrelated thing being not found (e.g.
    /// an old host's classifier failing with "agent 'show' not found",
    /// because it read `show` as an agent name) is not mistaken for "this
    /// run does not exist" just because it happens to contain the words
    /// "not found". Absence of that marker defaults to `Unsupported` — the
    /// safe default, since a false `NotFound` (hiding a real run) is worse
    /// than an occasional over-cautious `Unsupported`.
    async fn get_run(&self, run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
        // NOTE the flag order: `--format json` must precede `run`, because
        // `Cmd::Run` is trailing_var_arg and swallows everything after it —
        // see `remote_json_rows`'s callers / cmd::run's module doc.
        match self
            .remote_json_item(&["--format", "json", "run", "show", run_id])
            .await
        {
            Ok(v) => Ok(v),
            Err(e) => {
                let message = e.to_string();
                let message_lower = message.to_lowercase();
                if message_lower.contains("not found") && message.contains(run_id) {
                    // The remote ran `run show` and explicitly said the run
                    // is absent — believe it.
                    tracing::warn!(
                        host_id = %self.host_id,
                        run_id = %run_id,
                        error = %e,
                        "get_run: remote reported run not found"
                    );
                    return Err(HostConnectorError::NotFound(run_id.to_string()));
                }
                // Anything else: the host cannot report, not "the run is
                // absent" — never NotFound.
                Err(self.cannot_report("run show", e))
            }
        }
    }

    async fn approve_run(&self, run_id: &str, mode: &str) -> Result<(), HostConnectorError> {
        if mode.is_empty() {
            self.remote_workflow(&["approve", run_id]).await
        } else {
            self.remote_workflow(&["approve", run_id, "--mode", mode])
                .await
        }
    }

    async fn reject_run(
        &self,
        run_id: &str,
        reason: Option<&str>,
    ) -> Result<(), HostConnectorError> {
        match reason {
            Some(r) => {
                self.remote_workflow(&["reject", run_id, "--reason", r])
                    .await
            }
            None => self.remote_workflow(&["reject", run_id]).await,
        }
    }

    async fn cancel_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.remote_workflow(&["cancel", run_id]).await
    }

    /// Join the tail pump's terminal work for `run_id`. See the trait doc
    /// for why this exists; see [`PumpHandle`] / [`PUMP_FINALIZE_TIMEOUT`]
    /// for the mechanism and the bound. No pump registered ⇒ nothing to
    /// wait for (already finished, or never launched by this process).
    async fn await_run_mirror(&self, run_id: &str) {
        let handle = self.pumps.lock().unwrap().get(run_id).cloned();
        let Some(PumpHandle { mut done, nudge }) = handle else {
            return;
        };
        nudge.notify_one();
        let wait = async {
            loop {
                if *done.borrow_and_update() {
                    break;
                }
                // Err ⇒ the sender dropped (pump task gone) — nothing more
                // will ever arrive; treat as done.
                if done.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(PUMP_FINALIZE_TIMEOUT, wait)
            .await
            .is_err()
        {
            tracing::warn!(
                host_id = %self.host_id,
                run_id,
                bound_secs = PUMP_FINALIZE_TIMEOUT.as_secs(),
                "tail pump did not finish its terminal work within the bound; \
                 the mirrored transcript for this run may be incomplete"
            );
        }
    }

    /// Cooperatively pause a remote in-flight run.
    ///
    /// Same mechanism as [`cancel_run`](Self::cancel_run): a one-shot,
    /// blocking `rupu workflow pause <run_id>` on the remote host. That
    /// command (the exact primitive `LocalHostConnector::pause_run` uses
    /// in-process) flips the remote's own `RunStore` record to `Paused` and
    /// writes the pause marker the *already-running* detached
    /// `rupu workflow run`/`rupu run` process polls (~every 250ms) — so the
    /// remote's own in-process executor genuinely honors the pause at its
    /// next safe boundary. Quick, like `cancel`/`approve`/`reject` — no
    /// detach needed.
    /// `cat` the per-run `launch.log` that [`Self::detach_launch`] pointed the
    /// detached process's stderr at. `None` when the log is absent or empty
    /// (the launch is fine, or hasn't written anything yet), when the host
    /// can't be reached, or when `run_id` fails [`is_safe_run_id`] — this id
    /// arrives from callers, not from our own minting, and is interpolated
    /// unquoted into a `$HOME/...` path, so an id outside the alphabet is
    /// refused without touching the host. The excerpt is bounded to the last
    /// [`LAUNCH_DIAGNOSTICS_MAX_CHARS`].
    async fn launch_diagnostics(&self, run_id: &str) -> Option<String> {
        if !is_safe_run_id(run_id) {
            return None;
        }
        let cmd = format!("cat {}", remote_launch_log(run_id));
        let out = self.exec.run(&cmd).await.ok()?;
        if !out.success {
            return None;
        }
        let text = out.stdout.trim();
        if text.is_empty() {
            return None;
        }
        Some(tail_chars(text, LAUNCH_DIAGNOSTICS_MAX_CHARS))
    }

    /// Ask the host directly whether this run's process ever started, without
    /// going through `run.json` — which for an agent run is written only when
    /// the agent finishes. One ssh round trip; see
    /// [`remote_start_evidence_cmd`] for what counts as evidence and why the
    /// run directory and `launch.log` deliberately do not.
    async fn run_start_evidence(&self, run_id: &str) -> RunStartEvidence {
        probe_run_start_evidence(self.exec.as_ref(), run_id).await
    }

    async fn pause_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.remote_workflow(&["pause", run_id]).await
    }

    /// Resume a `Paused` remote run.
    ///
    /// Unlike `cancel`/`pause` (a quick status flip on an already-live or
    /// already-stopped process), resuming re-enters `run_workflow` from the
    /// persisted checkpoint — the same shape as [`launch_run`](Self::launch_run),
    /// not a fast operation. So this dispatches the existing
    /// `rupu workflow resume <run_id>` command (which already accepts a
    /// `Paused` run — see the T4 commit) as a **detached** remote process
    /// (`Self::detach`, the same wrapping `launch_run` uses) rather than
    /// through `remote_workflow`'s blocking exec, which would otherwise tie
    /// up this call until the entire resumed workflow finished.
    ///
    /// The run can finish — or be cancelled — between the web "Resume" and
    /// the remote command loading it, and a bare `workflow resume` takes a
    /// failed/rejected/cancelled run as an operator retry and runs it
    /// again. So a remote advertising [`CAP_WORKFLOW_RESUME_IF_UNFINISHED`]
    /// gets `--if-unfinished`, which refuses a finished run; the remote
    /// checks its own features in the same command ([`resume_command`]).
    /// An older remote's clap would reject the flag, failing the detached
    /// resume without a trace, so it gets the bare command and keeps the
    /// window — logged here; the API's `paused` check before this call
    /// narrows it.
    async fn resume_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        let _clear = self.listings.clear_on_drop();
        let out = self
            .exec
            .run(&resume_command(run_id))
            .await
            .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
        if !out.success {
            return Err(HostConnectorError::Unreachable(out.stderr));
        }
        if out.stdout.lines().any(|line| line.trim() == RESUME_BARE) {
            tracing::warn!(
                host_id = %self.host_id,
                run_id,
                "the host's rupu does not advertise `{CAP_WORKFLOW_RESUME_IF_UNFINISHED}` \
                 (it predates the flag, or `rupu {FEATURES_SUBCOMMAND}` failed there); resumed \
                 without `--if-unfinished`, so a run that finishes before the resume loads it \
                 is retried — upgrade rupu on the host"
            );
        }
        Ok(())
    }

    /// Archive a terminal remote run via `rupu workflow archive-run <run_id>`.
    async fn archive_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.remote_workflow(&["archive-run", run_id]).await
    }

    /// Restore an archived remote run via `rupu workflow restore-run <run_id>`.
    async fn restore_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.remote_workflow(&["restore-run", run_id]).await
    }

    /// Permanently delete a remote run via
    /// `rupu workflow delete-run <run_id> --force` (the CLI requires
    /// `--force` to confirm; this connector always passes it since this IS
    /// the confirmed delete path, one hop removed). The remote CLI's own
    /// `delete-run` now re-checks terminal status itself
    /// (`delete_run_with_store` in `cmd/workflow.rs`, mirroring the LOCAL
    /// branch's `delete_run_checked` guard) and refuses — even under
    /// `--force` — to remove a non-terminal run's directory out from under a
    /// process still writing it. `remote_workflow` classifies that refusal's
    /// stderr as `HostConnectorError::Invalid` (409), not `Unreachable`.
    async fn delete_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.remote_workflow(&["delete-run", run_id, "--force"])
            .await
    }

    /// The mirrored stream, complete only when the pump's terminal pull
    /// replaced it with the host's file after the run was terminal (see
    /// [`pump_catch_up_ledgers`]). Otherwise it is what the tail delivered,
    /// which can miss the last lines.
    async fn land_run_netflow(
        &self,
        _run_id: &str,
        _terminal: bool,
        _runs_root: &std::path::Path,
    ) -> Result<NetflowLanding, HostConnectorError> {
        Ok(NetflowLanding::ByMirror)
    }
    async fn unit_coverage(&self, run_id: &str) -> Result<CoverageRead, HostConnectorError> {
        // The mark BEFORE the bytes: it is written only after the
        // authoritative replace landed, so bytes read after seeing it are that
        // copy. Read the other way round, a replace landing in between would
        // pair the tailed bytes with "complete".
        let complete = self.mirror.coverage_complete(run_id).await;
        let bytes = crate::host::connector::mirror_unit_coverage(&self.run_store, run_id).await?;
        Ok(CoverageRead { bytes, complete })
    }

    /// Shells `rupu __message list` on the remote (no listing cache: a
    /// message view is read when asked for, never on a page's poll of the
    /// host list).
    async fn list_messages(
        &self,
        id: &str,
        q: ViewQuery,
    ) -> Result<MessagesView, HostConnectorError> {
        self.message_call(message_list_argv(id, &q), false).await
    }

    /// Shells `rupu __message send`. A message changes nothing the listing
    /// cache holds, so the cache is left alone.
    async fn send_operator_message(
        &self,
        id: &str,
        msg: OperatorMessageRequest,
    ) -> Result<OperatorSendReply, HostConnectorError> {
        self.message_call(message_send_argv(id, &msg), msg.expected_run_id.is_some())
            .await
    }

    /// Shells `rupu __board <id>` (no listing cache: a board is read when
    /// asked for).
    async fn run_board(
        &self,
        id: &str,
    ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
        if crate::host::messages::MessageRoute::of_id(id)
            != Some(crate::host::messages::MessageRoute::Runs)
        {
            return Err(HostConnectorError::NotFound(format!("no run `{id}`")));
        }
        self.helper_call(
            &board_command(id),
            "__board",
            crate::node::protocol::CAP_RUN_BOARD,
            BOARD_UNSUPPORTED,
        )
        .await
    }

    async fn pull_finding_artifact(
        &self,
        sha256: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> Result<(), HostConnectorError> {
        crate::host::connector::validate_sha256(sha256)?;
        // One invocation per pull (no connection bursts at the host). An
        // older remote rupu has no `__findings` and fails with clap's
        // unknown-subcommand error, which becomes an actionable Unsupported
        // rather than clap's raw text as the unavailable reason.
        let cmd = build_remote_command(&[
            "rupu".into(),
            "__findings".into(),
            "artifact".into(),
            sha256.to_string(),
        ]);
        match self.exec.run_to_file(&cmd, dest, max_bytes).await {
            Ok(_) => Ok(()),
            Err(RemoteExecError::NonZero { stderr, .. })
                if stderr.contains("unrecognized subcommand '__findings'") =>
            {
                Err(HostConnectorError::Unsupported(format!(
                    "host {} runs a rupu without artifact pulls; upgrade rupu there",
                    self.host_id
                )))
            }
            Err(e) => Err(map_remote_err(e)),
        }
    }

    async fn stream_run_events(&self, run_id: &str) -> Result<EventByteStream, HostConnectorError> {
        self.stream_run_events_after(run_id, 0).await
    }

    async fn stream_run_events_after(
        &self,
        run_id: &str,
        after: u64,
    ) -> Result<EventByteStream, HostConnectorError> {
        mirror_stream_run_events(&self.run_store, &self.host_id, run_id, after).await
    }

    async fn get_transcript(&self, path: &str) -> Result<serde_json::Value, HostConnectorError> {
        read_transcript_file(path).await
    }

    fn local_transcript_path(&self, recorded: &Path) -> PathBuf {
        crate::host::transcript_paths::cache_path(&self.global_dir(), &self.host_id, recorded)
            .unwrap_or_else(|| recorded.to_path_buf())
    }

    async fn pull_transcript(
        &self,
        run_id: &str,
        recorded: &Path,
        terminal: bool,
    ) -> Result<(), HostConnectorError> {
        let cache = self.authorize_remote_transcript(run_id, recorded).await?;
        // A live tail is already filling this cache from byte zero, and holds
        // an append handle on its inode. Pulling would `rename` a fresh file
        // over that dentry, stranding the feed on an unlinked inode: the SSE
        // stream goes permanently quiet, and because `alive()` stays true,
        // every later subscriber joins the same zombie. The web panel mounts a
        // GET and a stream for the same path, so this is the common case, not
        // an edge one. Step aside — the handler serves the file the feed fills.
        if self.lazy.has_live_feed(&cache).await {
            return Ok(());
        }
        let remote = recorded
            .to_str()
            .ok_or_else(|| HostConnectorError::Invalid("non-UTF-8 transcript path".into()))?;
        if remote.contains('\0') {
            return Err(HostConnectorError::Invalid(
                "transcript path contains NUL".into(),
            ));
        }
        let out = self
            .exec
            .run(&single_cat_command(remote))
            .await
            .map_err(|e| HostConnectorError::Unreachable(e.to_string()))?;
        if !out.success && out.stdout.is_empty() {
            return Err(HostConnectorError::Unreachable(format!(
                "host {} did not answer: {}",
                self.host_id,
                out.stderr.trim()
            )));
        }
        let body = if out.stdout.trim_end() == NO_FILE_SENTINEL {
            String::new()
        } else {
            out.stdout
        };
        write_cache_file(cache, body, terminal).await
    }

    async fn ensure_transcript_feed(
        &self,
        run_id: &str,
        recorded: &Path,
    ) -> Result<FeedGuard, HostConnectorError> {
        let cache = self.authorize_remote_transcript(run_id, recorded).await?;
        let remote = recorded
            .to_str()
            .ok_or_else(|| HostConnectorError::Invalid("non-UTF-8 transcript path".into()))?;
        // Same guard `pull_transcript` applies: a NUL truncates the path in
        // the shell command we are about to build.
        if remote.contains('\0') {
            return Err(HostConnectorError::Invalid(
                "transcript path contains NUL".into(),
            ));
        }
        match self.lazy.subscribe(remote, &cache).await {
            Ok(Some(handle)) => Ok(FeedGuard::holding(Box::new(handle))),
            Ok(None) => Ok(FeedGuard::noop()),
            Err(e) => Err(HostConnectorError::Unreachable(e.to_string())),
        }
    }

    /// SSH/Tunnel/Bucket runs are created in, and tailed into, the
    /// coordinator's own `RunStore` by `NodeMirror`, so run-scoped detail
    /// endpoints read that mirror instead of the wire.
    fn serves_runs_from_local_mirror(&self) -> bool {
        true
    }

    /// Every command is its own `ssh` process (no ControlMaster).
    fn connects_per_request(&self) -> bool {
        true
    }

    /// SSH's `launch_agent` passes `AgentLaunchRequest.run_id` through to the
    /// remote as `rupu run --run-id <id>`, so a coordinator-minted id is the
    /// id the run actually executes under.
    fn honours_supplied_run_id(&self) -> bool {
        true
    }

    async fn proxy_get_json(
        &self,
        _path_and_query: &str,
    ) -> Result<serde_json::Value, HostConnectorError> {
        Err(HostConnectorError::Invalid(
            "proxy_get_json is not supported for ssh hosts".into(),
        ))
    }

    /// Enumerate remote sessions by shelling `rupu session list --format json`
    /// over `ssh` (sessions aren't mirrored to a local store the way runs are).
    /// Returns the `rows` array from the CLI report.
    async fn list_sessions(
        &self,
        scope: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        // The CLI lists active sessions by default; `--archived` restricts
        // to the archived scope. "active"/None → default (no flag).
        let mut argv = vec!["session", "list", "--format", "json"];
        if let Some("archived") = scope {
            argv.push("--archived");
        }
        self.cached_rows(&argv).await
    }

    /// Archive an active remote session via `rupu session archive <id>`.
    /// Fetch one session's detail by shelling `rupu session show <id>
    /// --format json`, renaming the report's human-table field labels to the
    /// API's. Sessions aren't mirrored to a local store the way runs are, so
    /// this is a real remote read.
    ///
    /// No `usage` block: this connector carries no pricing config (see
    /// [`SshHostConnector::new`]), so the caller prices the session from the
    /// token counts reported here.
    async fn get_session(&self, id: &str) -> Result<serde_json::Value, HostConnectorError> {
        let item = self.session_show_item(id).await?;
        Ok(session_item_to_api_shape(&item))
    }

    /// The session's runs, read out of the same `session show` report
    /// [`get_session`](Self::get_session) uses — one ssh round trip. The two
    /// routes are separate HTTP requests, so a detail page that loads both
    /// costs two; sessions are not mirrored locally, so there is nothing
    /// cheaper to read.
    async fn session_runs(&self, id: &str) -> Result<serde_json::Value, HostConnectorError> {
        let item = self.session_show_item(id).await?;
        Ok(item
            .get("runs")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new())))
    }

    /// Read one run's flow records by shelling `rupu netflow show
    /// <run_id> --format json`. The remote performs the same
    /// ledger+transcript merge the CP does locally (both call
    /// `rupu_cp::api::netflow::run_scoped_flows_and_dropped`); enrichment
    /// and filtering happen on our side.
    async fn run_netflow(&self, run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
        let report = self
            .remote_json(&["--format", "json", "netflow", "show", run_id])
            .await
            .map_err(|e| self.cannot_report("netflow show", e))?;
        Ok(serde_json::json!({
            "flows": report.get("rows").cloned().unwrap_or_else(|| serde_json::Value::Array(Vec::new())),
            // A dropped record is data the sink could not write; carrying the
            // count is the only trace it existed. Never fold it into zero.
            "dropped_total": report.get("dropped_total").and_then(|v| v.as_u64()).unwrap_or(0),
        }))
    }

    /// Roll up this host's usage by shelling `rupu usage --format json`.
    ///
    /// The remote prices with ITS own config — the same property the HTTP
    /// path has, since that proxies the remote's `/api/usage`.
    async fn usage_rollup(
        &self,
        since: &str,
        until: &str,
        group_by: &str,
    ) -> Result<serde_json::Value, HostConnectorError> {
        self.remote_json(&[
            "--format",
            "json",
            "usage",
            "--since",
            since,
            "--until",
            until,
            "--group-by",
            group_by,
        ])
        .await
    }

    /// One ssh round trip: the remote CLI walks the session's transcripts
    /// and returns the finished series, rather than this connector fetching
    /// each run's transcript separately.
    async fn session_usage_timeline(
        &self,
        id: &str,
    ) -> Result<serde_json::Value, HostConnectorError> {
        let rows = self
            .remote_json_rows(&["--format", "json", "session", "usage-timeline", id])
            .await
            .map_err(|e| {
                // The remote RAN the command and said the session is absent:
                // that is a 404, not "this host cannot answer". Without this
                // arm a plain missing session was reported as an
                // out-of-date remote — false, and it sends an operator to
                // upgrade a host that is already current.
                if Self::says_session_absent(&e.to_string(), id) {
                    return HostConnectorError::NotFound(id.to_string());
                }
                self.cannot_report("session usage-timeline", e)
            })?;
        Ok(serde_json::Value::Array(rows))
    }

    async fn archive_session(&self, id: &str) -> Result<(), HostConnectorError> {
        self.remote_session(&["archive", id]).await
    }

    /// Restore an archived remote session via `rupu session restore <id>`.
    async fn restore_session(&self, id: &str) -> Result<(), HostConnectorError> {
        self.remote_session(&["restore", id]).await
    }

    /// Permanently delete a remote session via
    /// `rupu session delete <id> --force`.
    async fn delete_session(&self, id: &str) -> Result<(), HostConnectorError> {
        self.remote_session(&["delete", id, "--force"]).await
    }

    /// Archive a standalone remote transcript via `rupu transcript archive
    /// <id> [--ignore-liveness]`.
    async fn archive_transcript(
        &self,
        id: &str,
        ignore_liveness: bool,
    ) -> Result<(), HostConnectorError> {
        if ignore_liveness {
            self.remote_transcript(&["archive", id, "--ignore-liveness"])
                .await
        } else {
            self.remote_transcript(&["archive", id]).await
        }
    }

    /// Permanently delete a remote transcript via
    /// `rupu transcript delete <id> --force [--ignore-liveness]`.
    async fn delete_transcript(
        &self,
        id: &str,
        ignore_liveness: bool,
    ) -> Result<(), HostConnectorError> {
        if ignore_liveness {
            self.remote_transcript(&["delete", id, "--force", "--ignore-liveness"])
                .await
        } else {
            self.remote_transcript(&["delete", id, "--force"]).await
        }
    }

    /// Standalone agent runs via `rupu transcript list --format json`, reshaped
    /// to the `AgentRunRow` wire shape. Covers standalone `rupu run` runs; it
    /// does not include session-owned runs (which the local view merges in).
    async fn list_agent_runs(&self) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let rows = self
            .cached_rows(&["transcript", "list", "--format", "json"])
            .await?;
        Ok(rows.iter().map(transcript_row_to_agent_run).collect())
    }

    /// Autoflow cycle summaries aggregated from `rupu autoflow history`.
    async fn list_autoflow_runs(&self) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let rows = self
            .cached_rows(&["autoflow", "history", "--format", "json"])
            .await?;
        Ok(history_rows_to_autoflow_cycles(&rows))
    }

    /// Autoflow events via `rupu autoflow history --format json`, reshaped to
    /// the `AutoflowEventRow` wire shape.
    async fn list_autoflow_events(&self) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let rows = self
            .cached_rows(&["autoflow", "history", "--format", "json"])
            .await?;
        Ok(rows.iter().map(history_row_to_autoflow_event).collect())
    }

    /// Build this host's dashboard contribution by shelling the remote CLI
    /// exactly twice: `rupu run list` and `rupu autoflow history`. Every
    /// `RemoteExec::run` spawns a fresh ssh process with a full handshake (no
    /// ControlMaster multiplexing), so this deliberately stays coarse — no
    /// per-panel round-trips.
    ///
    /// Errors split on WHO failed. An ssh transport failure (host down,
    /// connection dropped; see [`is_ssh_transport_failure`]) passes through
    /// as [`HostConnectorError::Unreachable`], rendered as offline. A failure
    /// in the remote rupu itself (an old rupu without `run list`) yields
    /// [`HostConnectorError::Unsupported`] ("needs a newer rupu"). Neither
    /// ever produces zeroed data: a host that cannot report is not a host
    /// with no runs.
    async fn dashboard_summary(
        &self,
        range: crate::host::dashboard_summary::DashboardRange,
    ) -> Result<crate::host::dashboard_summary::DashboardSummary, HostConnectorError> {
        use crate::host::dashboard_summary::*;

        let run_rows = self.cached_run_list().await.map_err(|e| {
                tracing::warn!(host_id = %self.host_id, error = %e, "dashboard_summary: run list failed");
                run_list_failure(&self.host_id, e)
            })?;
        let cycle_rows = self.list_autoflow_runs().await.unwrap_or_else(|e| {
            // Degrade to empty, but never silently: an IO/remote failure must
            // not be indistinguishable from "this host has no cycles" (spec
            // §4.1). Matches `LocalHostConnector::dashboard_summary`'s
            // `collect_cycle_rollups` failure handling.
            tracing::warn!(host_id = %self.host_id, error = %e, "dashboard_summary: list_autoflow_runs failed; reporting no cycles");
            Vec::new()
        });
        // NOTE: `run_rows` are `RunListRow`-shaped (id / workflow_name / status /
        // started_at / finished_at / trigger / usage / turns / duration_ms).
        // `rupu run list` emits that type verbatim so remote == local by
        // construction; there is deliberately NO mapper. The id field is `id`.

        let now = chrono::Utc::now();
        let since = range.since(now);
        let in_range = |t: chrono::DateTime<chrono::Utc>| since.map(|s| t >= s).unwrap_or(true);

        // CycleCounts: `total` is the count of history-derived cycles in
        // range. `clean`/`with_failures` stay `None` — never read from
        // `ran_cycles`/`skipped_cycles`/`failed_cycles` on these rows: those
        // keys come from `history_rows_to_autoflow_cycles`, which hardcodes
        // them to the JSON literal `0` because `rupu autoflow history`'s
        // per-event stream carries no ran/skipped/failed rollup (confirmed by
        // inspecting `--format json` output — event rows have no such fields
        // at all). Reading them here would parse a fabricated zero, not a
        // reported one; this host genuinely does not know the breakdown, so
        // it must say so via `None`, not fabricate it (established during the
        // final-review I4 fix).
        let cycles_total = cycle_rows
            .iter()
            .filter(|c| {
                c.get("started_at")
                    .and_then(|v| v.as_str())
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| in_range(t.with_timezone(&chrono::Utc)))
                    .unwrap_or(false)
            })
            .count() as u64;

        let mut active = ActiveCounts::default();
        let mut terminal_buckets: std::collections::BTreeMap<
            chrono::DateTime<chrono::Utc>,
            TerminalBucket,
        > = Default::default();
        let mut throughput_buckets: std::collections::BTreeMap<
            chrono::DateTime<chrono::Utc>,
            ThroughputBucket,
        > = Default::default();
        // The RUNNING run with the OLDEST started_at, tracked as (run_id,
        // workflow_name, started_at) so `age_ms` can be computed once at the
        // end against a single `now`. Deliberately narrower than "every
        // non-terminal row" — see the matching comment in
        // `summary_build::build_summary`: this field pairs with
        // `active.running` on the "Active now" tile, so an older
        // awaiting/paused/pending row must never win it over a running one.
        let mut longest: Option<(String, String, chrono::DateTime<chrono::Utc>)> = None;

        for row in &run_rows {
            let (Some(id), Some(status), Some(started)) = (
                // `id`, NOT `run_id` — see note above.
                row.get("id").and_then(|v| v.as_str()),
                row.get("status").and_then(|v| v.as_str()),
                row.get("started_at").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            let Ok(started_at) = chrono::DateTime::parse_from_rfc3339(started) else {
                continue;
            };
            let started_at = started_at.with_timezone(&chrono::Utc);
            if !in_range(started_at) {
                continue;
            }
            let trigger = row
                .get("trigger")
                .and_then(|v| v.as_str())
                .unwrap_or("manual");
            let workflow_name = row
                .get("workflow_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            match status {
                "running" => active.running += 1,
                "awaiting_approval" => active.awaiting_approval += 1,
                "paused" => active.paused += 1,
                "pending" => active.pending += 1,
                _ => {}
            }

            let terminal = matches!(status, "completed" | "failed" | "rejected" | "cancelled");
            if status == "running" {
                longest = Some(match longest {
                    // The current candidate started at or before this row —
                    // it is the same age or older, so it stays the
                    // longest-running candidate.
                    Some((lid, lname, lstarted)) if lstarted <= started_at => {
                        (lid, lname, lstarted)
                    }
                    _ => (id.to_string(), workflow_name.clone(), started_at),
                });
            }
            if terminal {
                // Truncate to midnight-UTC through the SAME `day_key` the
                // local connector and `fill_bucket_grid` use. Keying on a
                // `String` day but stamping `ts` with the raw `started_at`
                // (the pre-fix behavior) meant `ts` never equalled a
                // midnight fill-grid cursor, so this host's buckets were
                // silently dropped after merging with any other host's —
                // see the regression test in `api::dashboard`.
                let key = crate::host::summary_build::day_key(started_at);
                let b = terminal_buckets.entry(key).or_insert(TerminalBucket {
                    ts: key,
                    completed: 0,
                    failed: 0,
                    rejected: 0,
                    cancelled: 0,
                });
                match status {
                    "completed" => b.completed += 1,
                    "failed" => b.failed += 1,
                    "rejected" => b.rejected += 1,
                    "cancelled" => b.cancelled += 1,
                    _ => {}
                }
            }

            // Throughput: every run in range counts once, keyed by the day it
            // STARTED and by trigger — same day-key alignment as
            // `terminal_buckets`, and matching the local connector: a
            // still-running run counts here even though it never reaches
            // `terminal_buckets`.
            let tkey = crate::host::summary_build::day_key(started_at);
            let tb = throughput_buckets.entry(tkey).or_insert(ThroughputBucket {
                ts: tkey,
                manual: 0,
                cron: 0,
                event: 0,
            });
            match trigger {
                "cron" => tb.cron += 1,
                "event" => tb.event += 1,
                _ => tb.manual += 1,
            }
        }

        let active_longest = longest.map(|(run_id, workflow_name, started_at)| ActiveLongest {
            run_id,
            workflow_name,
            age_ms: (now - started_at).num_milliseconds().max(0) as u64,
        });

        Ok(DashboardSummary {
            active,
            active_longest,
            // Deliberately NOT zero-filled here (unlike the local connector):
            // this host emits only the days it actually saw activity for, and
            // the fleet-wide zero-fill happens once, after the merge, in
            // `api::dashboard::merge_dashboard_summaries` — the only place
            // that has visibility into every host's range.
            terminal_buckets: terminal_buckets.into_values().collect(),
            throughput_buckets: throughput_buckets.into_values().collect(),
            cycles: CycleCounts {
                total: cycles_total,
                clean: None,
                with_failures: None,
            },
            // Findings are not exposed by the CLI. `None`, NOT `Some(0)` —
            // this host does not report findings at all, and `Some(0)` would
            // be indistinguishable from a genuine zero-findings host once
            // summed at the aggregation layer. `api::dashboard` sums only
            // `Some` values and flags the aggregate `findings_partial` when
            // any reporting host contributed `None`.
            findings_open: None,
            // SSH shells to the remote `rupu` CLI, which has no fleet-inventory
            // surface. Report nothing rather than zeros — the merge raises
            // `fleet_partial` so the strip says so.
            fleet: crate::host::dashboard_summary::FleetCounts::default(),
            captured_at: now,
            hosts_without_customer: Vec::new(),
        })
    }

    // ── Workspace sync ─────────────────────────────────────────────────────────
    //
    // The wire-encoded payload/delta are shipped as raw stdin/stdout bytes to
    // the remote `rupu __workspace` helper via `RemoteExec::run_bytes`, which
    // runs the codec via the *remote* `rupu` binary — the host needs no
    // git/tar of its own, and the bytes never pass through a lossy UTF-8
    // decode. Only the single trailing "working dir" line printed by `stage`
    // is text, so it alone goes through `from_utf8_lossy`.
    async fn stage_workspace(&self, payload: Vec<u8>) -> Result<String, HostConnectorError> {
        if payload.len() > MAX_WORKSPACE_BYTES {
            return Err(HostConnectorError::Invalid(format!(
                "workspace payload {} bytes exceeds limit {MAX_WORKSPACE_BYTES}",
                payload.len()
            )));
        }
        let cmd = build_remote_command(&["rupu".into(), "__workspace".into(), "stage".into()]);
        let out = self
            .exec
            .run_bytes(&cmd, Some(payload))
            .await
            .map_err(map_remote_err)?;
        let line = String::from_utf8_lossy(&out);
        let dir = line.trim();
        if dir.is_empty() {
            return Err(HostConnectorError::Invalid(
                "remote stage returned no working dir".into(),
            ));
        }
        // Remote output enters the process here; check it once, at the
        // boundary, rather than trusting it at each later point of use.
        validate_staged_working_dir(dir)?;
        Ok(dir.to_string())
    }

    async fn collect_workspace_delta(
        &self,
        working_dir: &str,
    ) -> Result<Vec<u8>, HostConnectorError> {
        let cmd = build_remote_command(&[
            "rupu".into(),
            "__workspace".into(),
            "collect".into(),
            working_dir.to_string(),
        ]);
        let bytes = self
            .exec
            .run_bytes(&cmd, None)
            .await
            .map_err(map_remote_err)?;
        if bytes.len() > MAX_WORKSPACE_BYTES {
            return Err(HostConnectorError::Invalid(format!(
                "workspace delta {} bytes exceeds limit {MAX_WORKSPACE_BYTES}",
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    async fn discard_workspace(&self, working_dir: &str) -> Result<(), HostConnectorError> {
        let cmd = build_remote_command(&[
            "rupu".into(),
            "__workspace".into(),
            "discard".into(),
            working_dir.to_string(),
        ]);
        self.exec
            .run_bytes(&cmd, None)
            .await
            .map_err(map_remote_err)?;
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    /// A codename reaches the remote `rupu run` as `--codename` when its
    /// `rupu __features` lists `run.codename_flag`, else as `RUPU_CODENAME`
    /// (W6 §3.3) — decided by the remote in the one launch command, run here
    /// through a real shell against two fake remotes.
    #[test]
    fn a_launch_passes_the_codename_as_the_remote_can_take_it() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        let mut run = rupu_runtime::argv::AgentRun::new("triage", "run_01CODENAME");
        run.codename = Some("cobalt-harbor/heron#412".into());
        run.prompt = Some("-go".into());
        let cmd =
            SshHostConnector::detach_launch_argv(&RunArgv::Agent(run), "run_01CODENAME", None)
                .unwrap();
        for (features, want_flag) in [
            (r#"echo '{"features":["run.codename_flag"]}'"#, true),
            (r#"echo '{"features":["run.list"]}'"#, false),
            (
                "echo \"error: unrecognized subcommand '__features'\" >&2; exit 2",
                false,
            ),
        ] {
            let bin = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let seen = bin.path().join("seen");
            let rupu = bin.path().join("rupu");
            std::fs::write(
                &rupu,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = __features ]; then {features}; exit 0; fi\n\
                     printf '%s|' \"$@\" \"env=${{RUPU_CODENAME:-}}\" > '{s}.tmp'; mv '{s}.tmp' '{s}'\n",
                    s = seen.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&rupu, std::fs::Permissions::from_mode(0o755)).unwrap();
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&cmd)
                .env("HOME", home.path())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.path().display()))
                .output()
                .expect("the launch shell itself must run");
            assert!(out.status.success(), "{features}: {out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).contains(LAUNCH_CODENAME_ENV),
                !want_flag,
                "{features}: {out:?}"
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !seen.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{features}: never ran"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let got = std::fs::read_to_string(&seen).unwrap();
            let want = if want_flag {
                "run|triage|--run-id|run_01CODENAME|--codename|cobalt-harbor/heron#412|--prompt=-go|env=|"
            } else {
                "run|triage|--run-id|run_01CODENAME|--prompt=-go|env=cobalt-harbor/heron#412|"
            };
            assert_eq!(got, want, "{features}");
        }
    }

    /// A launch carrying workflow-step skills runs only on a remote whose
    /// `rupu __features` lists `agent.skills`, decided by the remote (through
    /// a real shell against fake remotes, with a codename so the codename
    /// gate shares the launch's one feature report) twice: by the gate
    /// command sent before the mirror run exists, and again by the launch
    /// command as a backstop. Any other remote prints
    /// [`LAUNCH_SKILLS_UNSUPPORTED`], and a remote with no `rupu` on its PATH
    /// prints [`LAUNCH_RUPU_NOT_FOUND`]; either command then runs nothing
    /// and leaves no run directory behind.
    #[test]
    fn a_launch_with_skills_runs_only_on_a_remote_advertising_them() {
        use super::*;
        let mut run = rupu_runtime::argv::AgentRun::new("triage", "run_01SKILLS");
        run.codename = Some("cobalt-harbor/heron#412".into());
        run.skills = vec!["pdf".into()];
        run.preload_skills = vec!["house-style".into()];
        run.prompt = Some("go".into());
        gated_launch_runs_only_where_advertised(
            run,
            &[(
                r#"{"features":["run.codename_flag","agent.findings_profile"]}"#,
                LAUNCH_SKILLS_UNSUPPORTED,
            )],
            "run|triage|--run-id|run_01SKILLS|--codename|cobalt-harbor/heron#412|\
             --skill|pdf|--preload-skill|house-style|--prompt=go|",
        );
    }

    /// A placed unit of an opted-out workflow (`--no-messaging`) runs only on
    /// a remote whose `rupu __features` lists `agent.no_messaging`, decided
    /// the same way; one carrying skills too is refused by whichever feature
    /// the remote lacks.
    #[test]
    fn a_no_messaging_launch_runs_only_on_a_remote_advertising_it() {
        use super::*;
        let mut run = rupu_runtime::argv::AgentRun::new("triage", "run_01QUIET");
        run.codename = Some("cobalt-harbor/heron#412".into());
        run.skills = vec!["pdf".into()];
        run.prompt = Some("go".into());
        run.messaging = LaunchMessaging::Off;
        gated_launch_runs_only_where_advertised(
            run,
            &[
                (
                    r#"{"features":["run.codename_flag","agent.skills"]}"#,
                    LAUNCH_NO_MESSAGING_UNSUPPORTED,
                ),
                (
                    r#"{"features":["run.codename_flag","agent.no_messaging"]}"#,
                    LAUNCH_SKILLS_UNSUPPORTED,
                ),
            ],
            "run|triage|--run-id|run_01QUIET|--codename|cobalt-harbor/heron#412|\
             --skill|pdf|--prompt=go|--no-messaging|",
        );
    }

    /// A placed unit of a workflow naming its messaging tools
    /// (`--messaging-tool`) runs only on a remote whose `rupu __features`
    /// lists `agent.messaging_tools`: one listing only `agent.no_messaging`
    /// is refused.
    #[test]
    fn a_messaging_tools_launch_runs_only_on_a_remote_advertising_it() {
        use super::*;
        let mut run = rupu_runtime::argv::AgentRun::new("triage", "run_01NARROW");
        run.codename = Some("cobalt-harbor/heron#412".into());
        run.prompt = Some("go".into());
        run.messaging = LaunchMessaging::Tools(vec!["msg.send".into(), "board.post".into()]);
        gated_launch_runs_only_where_advertised(
            run,
            &[(
                r#"{"features":["run.codename_flag","agent.no_messaging"]}"#,
                LAUNCH_MESSAGING_TOOLS_UNSUPPORTED,
            )],
            "run|triage|--run-id|run_01NARROW|--codename|cobalt-harbor/heron#412|\
             --prompt=go|--messaging-tool|msg.send|--messaging-tool|board.post|",
        );
    }

    /// Runs `run`'s precheck gate and its launch through a real shell against
    /// fake remotes: the current rupu launches it as `want_seen`; each
    /// `(features report, marker)` remote, a rupu predating `__features`
    /// (its first gate's marker) and a remote with no rupu on its PATH print
    /// their marker and leave nothing behind.
    fn gated_launch_runs_only_where_advertised(
        run: rupu_runtime::argv::AgentRun,
        lacking: &[(&str, &str)],
        want_seen: &str,
    ) {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        let report =
            serde_json::to_string(&crate::node::protocol::FeaturesReport::current()).unwrap();
        let run_id = run.run_id.clone();
        let argv = RunArgv::Agent(run);
        let cmd = SshHostConnector::detach_launch_argv(&argv, &run_id, None).unwrap();
        let gate = SshHostConnector::launch_gate_command(&argv).expect("a precheck gate");
        // (why, `__features` body, rupu on PATH, marker printed — none = launches)
        let mut cases = vec![(
            "current rupu".to_string(),
            format!("echo '{report}'"),
            true,
            None,
        )];
        for (features, marker) in lacking {
            cases.push((
                format!("rupu listing {features}"),
                format!("echo '{features}'"),
                true,
                Some(*marker),
            ));
        }
        cases.push((
            "rupu predating __features".to_string(),
            "echo \"error: unrecognized subcommand '__features'\" >&2; exit 2".to_string(),
            true,
            Some(launch_gates(&argv).next().unwrap().marker),
        ));
        cases.push((
            "no rupu on the PATH".to_string(),
            format!("echo '{report}'"),
            false,
            Some(LAUNCH_RUPU_NOT_FOUND),
        ));
        let markers: Vec<&str> = LAUNCH_GATES
            .iter()
            .map(|g| g.marker)
            .chain([LAUNCH_RUPU_NOT_FOUND])
            .collect();
        for (why, features, on_path, marker) in cases {
            let bin = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let seen = bin.path().join("seen");
            let rupu = bin.path().join("rupu");
            let probes = bin.path().join("probes");
            std::fs::write(
                &rupu,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = __features ]; then echo x >> '{p}'; {features}; exit 0; fi\n\
                     printf '%s|' \"$@\" > '{s}.tmp'; mv '{s}.tmp' '{s}'\n",
                    p = probes.display(),
                    s = seen.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&rupu, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = if on_path {
                format!("{}:/usr/bin:/bin", bin.path().display())
            } else {
                "/usr/bin:/bin".to_string()
            };
            let run_shell = |what: &str, command: &str| {
                let _ = std::fs::remove_file(&probes);
                let out = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(command)
                    .env("HOME", home.path())
                    .env("PATH", &path)
                    .output()
                    .expect("the shell itself must run");
                assert!(out.status.success(), "{why}, {what}: {out:?}");
                let stdout = String::from_utf8_lossy(&out.stdout);
                let printed: Vec<&str> = markers
                    .iter()
                    .copied()
                    .filter(|m| stdout.lines().any(|l| l.trim() == *m))
                    .collect();
                assert_eq!(
                    printed,
                    marker.into_iter().collect::<Vec<_>>(),
                    "{why}, {what}: {out:?}"
                );
                if on_path {
                    assert_eq!(
                        std::fs::read_to_string(&probes).unwrap(),
                        "x\n",
                        "{why}, {what}: `rupu __features` runs once per command"
                    );
                }
            };
            run_shell("gate", &gate);
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!seen.exists(), "{why}: the gate launched the unit");
            assert!(
                !home.path().join(".rupu").exists(),
                "{why}: the gate left files on the remote"
            );
            run_shell("launch", &cmd);
            if marker.is_some() {
                std::thread::sleep(std::time::Duration::from_millis(300));
                assert!(!seen.exists(), "{why}: the unit ran without what it needs");
                assert!(
                    !home.path().join(".rupu").exists(),
                    "{why}: a refused launch left files on the remote"
                );
                continue;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !seen.exists() {
                assert!(std::time::Instant::now() < deadline, "{why}: never ran");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(std::fs::read_to_string(&seen).unwrap(), want_seen, "{why}");
            assert!(home
                .path()
                .join(format!(".rupu/runs/{run_id}/launch.log"))
                .is_file());
        }
    }

    /// No skills and messaging on: no launch gate in the command, and no
    /// precheck command.
    #[test]
    fn a_launch_without_skills_sends_no_skills_gate() {
        use super::*;
        let mut run = rupu_runtime::argv::AgentRun::new("triage", "run_01NOSKILLS");
        run.codename = Some("cobalt-harbor/heron#412".into());
        let argv = RunArgv::Agent(run);
        let cmd = SshHostConnector::detach_launch_argv(&argv, "run_01NOSKILLS", None).unwrap();
        for g in &LAUNCH_GATES {
            assert!(!cmd.contains(g.feature), "{cmd}");
            assert!(!cmd.contains(g.marker), "{cmd}");
        }
        assert_eq!(SshHostConnector::launch_gate_command(&argv), None);
    }

    /// No codename: one command, no feature probe.
    #[test]
    fn a_launch_without_a_codename_does_not_probe_the_remote() {
        use super::*;
        let run = rupu_runtime::argv::AgentRun::new("triage", "run_01PLAIN");
        let cmd = SshHostConnector::detach_launch_argv(&RunArgv::Agent(run), "run_01PLAIN", None)
            .unwrap();
        assert!(!cmd.contains(FEATURES_SUBCOMMAND), "{cmd}");
        assert!(
            cmd.contains("'rupu' 'run' 'triage' '--run-id' 'run_01PLAIN'"),
            "{cmd}"
        );
    }

    use super::*;
    use crate::host::runtime_liveness::{assert_runtime_live_while_parked_on, make_fifo};

    #[test]
    fn shell_escape_wraps_and_escapes_quotes() {
        assert_eq!(shell_escape("plain"), "'plain'");
        assert_eq!(shell_escape("a b"), "'a b'");
        assert_eq!(shell_escape("it's"), r#"'it'\''s'"#);
        assert_eq!(shell_escape("a;rm -rf /"), "'a;rm -rf /'");
        assert_eq!(shell_escape("$HOME"), "'$HOME'");
    }

    // Minor finding: a load-bearing safety refusal shelled over SSH must
    // classify as `Invalid` (→ 409 downstream), not `Unreachable` (→ 500).
    #[test]
    fn classify_remote_cli_failure_recognizes_session_ownership_refusal() {
        let err = classify_remote_cli_failure(
            "Error: transcript run_x is managed by session ses_1; use `rupu session archive|delete` instead",
        );
        assert!(
            matches!(err, HostConnectorError::Invalid(m) if m.contains("is managed by session"))
        );
    }

    #[test]
    fn classify_remote_cli_failure_recognizes_non_terminal_refusal() {
        let err = classify_remote_cli_failure(
            "Error: run run_x is not terminal (running) — cancel it first",
        );
        assert!(matches!(err, HostConnectorError::Invalid(_)));
    }

    #[test]
    fn classify_remote_cli_failure_recognizes_liveness_refusal() {
        let err = classify_remote_cli_failure("Error: transcript run_x appears to be running");
        assert!(matches!(err, HostConnectorError::Invalid(_)));
    }

    #[test]
    fn classify_remote_cli_failure_falls_back_to_unreachable() {
        let err =
            classify_remote_cli_failure("ssh: connect to host edge port 22: Connection refused");
        assert!(matches!(err, HostConnectorError::Unreachable(_)));
    }

    #[test]
    fn build_remote_command_escapes_each_token() {
        let argv = vec![
            "rupu".to_string(),
            "workflow".to_string(),
            "run".to_string(),
            "my workflow".to_string(),
            "--run-id".to_string(),
            "run_1".to_string(),
        ];
        assert_eq!(
            build_remote_command(&argv),
            "'rupu' 'workflow' 'run' 'my workflow' '--run-id' 'run_1'"
        );
    }

    #[test]
    fn ssh_argv_includes_flags_in_order() {
        let argv = ssh_argv(
            "deploy@edge",
            Some(2222),
            Some(std::path::Path::new("/k/id")),
            "'true'",
            SHORT_CALL_CONNECT_TIMEOUT_SECS,
        );
        // BatchMode present as two args: -o BatchMode=yes
        assert!(argv.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(argv.iter().any(|a| a == "-i") && argv.iter().any(|a| a == "/k/id"));
        assert!(argv.iter().any(|a| a == "-p") && argv.iter().any(|a| a == "2222"));
        assert_eq!(argv.last().unwrap(), "'true'");
        let pos_host = argv.iter().position(|a| a == "deploy@edge").unwrap();
        let pos_cmd = argv.len() - 1;
        assert!(pos_host < pos_cmd, "host must precede the remote command");
    }

    #[test]
    fn ssh_argv_omits_optional_flags() {
        let argv = ssh_argv(
            "edge",
            None,
            None,
            "'true'",
            SHORT_CALL_CONNECT_TIMEOUT_SECS,
        );
        assert!(!argv.iter().any(|a| a == "-i"));
        assert!(!argv.iter().any(|a| a == "-p"));
        assert!(argv.iter().any(|a| a == "edge"));
    }

    /// R5: the short request/response calls (`run` / `run_bytes`, backing
    /// `remote_json_rows` / `remote_json_item` / `remote_workflow` / `info`)
    /// must carry a bounded `ConnectTimeout` so a dead host resolves in ~3s
    /// instead of stalling the dashboard fan-out — the SSH analogue of the
    /// HTTP connector's 5s/30s bound.
    #[test]
    fn ssh_argv_short_call_uses_tight_connect_timeout() {
        let argv = ssh_argv(
            "edge",
            None,
            None,
            "'true'",
            SHORT_CALL_CONNECT_TIMEOUT_SECS,
        );
        assert!(argv.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "-o" && w[1] == "ConnectTimeout=3"),
            "short-call argv must set ConnectTimeout=3, got: {argv:?}"
        );
    }

    /// R5: the launch-path pump's long-lived `tail -F` ssh (`spawn_lines`,
    /// called only from `spawn_tail_pump`) is a streaming connection meant to
    /// stay open, not a probe — it must NOT be tightened to the short-call
    /// bound. It keeps its own (more generous) connect timeout.
    #[test]
    fn ssh_argv_pump_call_does_not_use_short_call_timeout() {
        let argv = ssh_argv("edge", None, None, "'tail -F x'", PUMP_CONNECT_TIMEOUT_SECS);
        assert!(
            !argv
                .windows(2)
                .any(|w| w[0] == "-o" && w[1] == "ConnectTimeout=3"),
            "pump argv must not carry the tightened short-call ConnectTimeout, got: {argv:?}"
        );
        assert_eq!(PUMP_CONNECT_TIMEOUT_SECS, 10);
    }

    #[test]
    fn parse_tail_marker_extracts_path() {
        assert_eq!(
            parse_tail_marker("==> /r/run_1/events.jsonl <=="),
            Some("/r/run_1/events.jsonl")
        );
        assert_eq!(parse_tail_marker(r#"{"some":"json"}"#), None);
        assert_eq!(parse_tail_marker(""), None);
    }

    #[tokio::test]
    async fn run_bytes_pipes_stdin_and_returns_stdout_bytes() {
        let exec = FakeExec::with_bytes_ok(b"DELTA".to_vec());
        let out = exec
            .run_bytes("rupu __workspace stage", Some(b"PAYLOAD".to_vec()))
            .await
            .expect("ok");
        assert_eq!(out, b"DELTA");
        let (cmd, stdin) = exec.last_bytes_call.lock().unwrap().clone().unwrap();
        assert_eq!(cmd, "rupu __workspace stage");
        assert_eq!(stdin.as_deref(), Some(&b"PAYLOAD"[..]));
    }

    #[tokio::test]
    async fn run_bytes_nonzero_exit_is_error() {
        let exec = FakeExec::with_bytes_err(RemoteExecError::NonZero {
            code: Some(2),
            stderr: "boom".into(),
        });
        let err = exec
            .run_bytes("rupu __workspace collect /x", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RemoteExecError::NonZero { code: Some(2), .. }
        ));
    }

    // ── SshHostConnector tests ────────────────────────────────────────────────

    use crate::host::connector::HostConnectorError;

    struct FakeExec {
        commands: std::sync::Mutex<Vec<String>>,
        tail_lines: Vec<String>,
        fail: bool,
        fail_stderr: String,
        /// If set, returned as stdout when `run()` is called for a `cat …`
        /// command on a `runs/<id>/…` path (i.e. `run.json`).
        cat_stdout: Option<String>,
        /// If set, returned as stdout for a `cat …/transcripts/<id>.jsonl`
        /// command (the pump's terminal transcript catch-up). `None` → empty
        /// stdout, which the pump treats as "no transcript".
        cat_transcript_stdout: Option<String>,
        /// If set, the transcript `cat` sleeps this long before answering —
        /// a slow remote, so a teardown test can catch the pump mid-`cat`.
        cat_transcript_delay: Option<std::time::Duration>,
        /// The `usage.jsonl` section of the pump's terminal ledger pull
        /// ([`ledger_pull_command`]). `None` → an empty section, which the
        /// pump treats as "no ledger".
        cat_usage_stdout: Option<String>,
        /// The `coverage.jsonl` section of the same pull. `None` → an empty
        /// section: the file is absent (an older host with no coverage
        /// stream) or empty.
        cat_coverage_stdout: Option<String>,
        /// The `netflow.jsonl` section of the same pull. `None` → an empty
        /// section: the file is absent (an older host with no netflow
        /// stream) or empty.
        cat_netflow_stdout: Option<String>,
        /// When set, the ledger pull fails in the ssh transport (no stdout,
        /// exit 255) — a throttled or dropped connection.
        ledger_pull_fails: bool,
        /// The exit status each section's `cat` reports in its trailer
        /// (`usage`, `coverage`, `netflow`); nonzero is a host-side read
        /// error mid-file, or an absent file.
        ledger_cat_status: (i32, i32, i32),
        /// If set, returned as stdout for the pump's batched terminal pull
        /// (`for p in …; do printf '==> %s <==' …; cat …; done`, Task 6).
        batch_cat_stdout: Option<String>,
        /// If set, returned as stdout for a `rupu … run show <id>` command
        /// (`get_run`), so a test can drive the dispatcher's poll sequence.
        show_stdout: Option<String>,
        /// If set, returned as stdout for a `cat …/runs/<id>/launch.log`
        /// command (`launch_diagnostics`) — the remote process's captured
        /// stderr. `None` → empty stdout, i.e. a launch that wrote nothing.
        launch_log_stdout: Option<String>,
        /// If set, returned as stdout for the run-start evidence probe
        /// (`remote_start_evidence_cmd`). `None` → empty stdout, which the
        /// probe classifies as `Unknown` — a host that did not answer.
        evidence_stdout: Option<String>,
        /// Scripted result for `run_bytes`, taken on first call.
        run_bytes_out: std::sync::Mutex<Option<Result<Vec<u8>, RemoteExecError>>>,
        /// Records the `(remote_command, stdin)` of the last `run_bytes` call.
        last_bytes_call: std::sync::Mutex<Option<(String, Option<Vec<u8>>)>>,
        /// How many times `run_bytes` was invoked.
        bytes_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeExec {
        fn ok(tail_lines: Vec<String>) -> Self {
            Self {
                commands: Default::default(),
                tail_lines,
                fail: false,
                fail_stderr: String::new(),
                cat_stdout: None,
                cat_transcript_stdout: None,
                cat_transcript_delay: None,
                cat_usage_stdout: None,
                cat_coverage_stdout: None,
                cat_netflow_stdout: None,
                ledger_pull_fails: false,
                ledger_cat_status: (0, 0, 0),
                batch_cat_stdout: None,
                show_stdout: None,
                launch_log_stdout: None,
                evidence_stdout: None,
                run_bytes_out: Default::default(),
                last_bytes_call: Default::default(),
                bytes_calls: Default::default(),
            }
        }

        fn offline(stderr: impl Into<String>) -> Self {
            Self {
                commands: Default::default(),
                tail_lines: vec![],
                fail: true,
                fail_stderr: stderr.into(),
                cat_stdout: None,
                cat_transcript_stdout: None,
                cat_transcript_delay: None,
                cat_usage_stdout: None,
                cat_coverage_stdout: None,
                cat_netflow_stdout: None,
                ledger_pull_fails: false,
                ledger_cat_status: (0, 0, 0),
                batch_cat_stdout: None,
                show_stdout: None,
                launch_log_stdout: None,
                evidence_stdout: None,
                run_bytes_out: Default::default(),
                last_bytes_call: Default::default(),
                bytes_calls: Default::default(),
            }
        }

        /// Variant for tail-pump tests: success dispatch, canned tail stream,
        /// and a canned `cat run.json` response.
        fn with_cat_stdout(tail_lines: Vec<String>, cat_stdout: impl Into<String>) -> Self {
            Self {
                commands: Default::default(),
                tail_lines,
                fail: false,
                fail_stderr: String::new(),
                cat_stdout: Some(cat_stdout.into()),
                cat_transcript_stdout: None,
                cat_transcript_delay: None,
                cat_usage_stdout: None,
                cat_coverage_stdout: None,
                cat_netflow_stdout: None,
                ledger_pull_fails: false,
                ledger_cat_status: (0, 0, 0),
                batch_cat_stdout: None,
                show_stdout: None,
                launch_log_stdout: None,
                evidence_stdout: None,
                run_bytes_out: Default::default(),
                last_bytes_call: Default::default(),
                bytes_calls: Default::default(),
            }
        }

        /// Variant for `run_bytes` tests: scripts a successful stdout-bytes
        /// response.
        fn with_bytes_ok(bytes: Vec<u8>) -> Self {
            Self {
                commands: Default::default(),
                tail_lines: vec![],
                fail: false,
                fail_stderr: String::new(),
                cat_stdout: None,
                cat_transcript_stdout: None,
                cat_transcript_delay: None,
                cat_usage_stdout: None,
                cat_coverage_stdout: None,
                cat_netflow_stdout: None,
                ledger_pull_fails: false,
                ledger_cat_status: (0, 0, 0),
                batch_cat_stdout: None,
                show_stdout: None,
                launch_log_stdout: None,
                evidence_stdout: None,
                run_bytes_out: std::sync::Mutex::new(Some(Ok(bytes))),
                last_bytes_call: Default::default(),
                bytes_calls: Default::default(),
            }
        }

        /// Variant for `run_bytes` tests: scripts a failing response.
        fn with_bytes_err(err: RemoteExecError) -> Self {
            Self {
                commands: Default::default(),
                tail_lines: vec![],
                fail: false,
                fail_stderr: String::new(),
                cat_stdout: None,
                cat_transcript_stdout: None,
                cat_transcript_delay: None,
                cat_usage_stdout: None,
                cat_coverage_stdout: None,
                cat_netflow_stdout: None,
                ledger_pull_fails: false,
                ledger_cat_status: (0, 0, 0),
                batch_cat_stdout: None,
                show_stdout: None,
                launch_log_stdout: None,
                evidence_stdout: None,
                run_bytes_out: std::sync::Mutex::new(Some(Err(err))),
                last_bytes_call: Default::default(),
                bytes_calls: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl RemoteExec for FakeExec {
        async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
            self.commands.lock().unwrap().push(remote.to_string());
            if self.fail {
                Ok(RemoteOutput {
                    stdout: String::new(),
                    stderr: self.fail_stderr.clone(),
                    success: false,
                })
            } else if remote.starts_with(LEDGER_PULL_PREFIX) {
                // The pump's terminal ledger pull: every section, framed
                // exactly as the real loop frames them.
                if self.ledger_pull_fails {
                    return Ok(RemoteOutput {
                        stdout: String::new(),
                        stderr: "kex_exchange_identification: read: Connection reset by peer"
                            .into(),
                        success: false,
                    });
                }
                let mut stdout = String::new();
                for (label, body, status) in [
                    (
                        LEDGER_USAGE,
                        &self.cat_usage_stdout,
                        self.ledger_cat_status.0,
                    ),
                    (
                        LEDGER_COVERAGE,
                        &self.cat_coverage_stdout,
                        self.ledger_cat_status.1,
                    ),
                    (
                        LEDGER_NETFLOW,
                        &self.cat_netflow_stdout,
                        self.ledger_cat_status.2,
                    ),
                ] {
                    stdout.push_str(&format!("==> {label} <==\n"));
                    stdout.push_str(body.as_deref().unwrap_or(""));
                    stdout.push_str(&format!("\n==> end {status} <==\n"));
                }
                Ok(RemoteOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            } else {
                // Return the canned stdout for the two `cat` shapes the pump
                // issues: `cat …/transcripts/<id>.jsonl` (terminal transcript
                // catch-up) vs `cat …/runs/<id>/run.json` (status poll).
                let stdout = if remote.starts_with("if [ -s ") {
                    self.evidence_stdout.clone().unwrap_or_default()
                } else if remote.contains("'show'") {
                    self.show_stdout.clone().unwrap_or_default()
                } else if remote.starts_with("for p in ") {
                    self.batch_cat_stdout.clone().unwrap_or_default()
                } else if remote.starts_with("cat ") {
                    if remote.contains("/launch.log") {
                        self.launch_log_stdout.clone().unwrap_or_default()
                    } else if remote.contains("/transcripts/") {
                        if let Some(d) = self.cat_transcript_delay {
                            tokio::time::sleep(d).await;
                        }
                        self.cat_transcript_stdout.clone().unwrap_or_default()
                    } else {
                        self.cat_stdout.clone().unwrap_or_default()
                    }
                } else {
                    String::new()
                };
                Ok(RemoteOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            }
        }

        fn spawn_lines(&self, remote: &str) -> Result<LineStream, RemoteExecError> {
            self.commands.lock().unwrap().push(remote.to_string());
            let lines: Vec<std::io::Result<String>> =
                self.tail_lines.iter().cloned().map(Ok).collect();
            // Chain a forever-pending tail to simulate real `tail -F`, which
            // never exits on its own.  The pump must terminate via the
            // cat-poll interval, not stream-end.
            let stream = futures_util::stream::iter(lines)
                .chain(futures_util::stream::pending::<std::io::Result<String>>());
            Ok(Box::pin(stream))
        }

        async fn run_bytes(
            &self,
            remote_command: &str,
            stdin: Option<Vec<u8>>,
        ) -> Result<Vec<u8>, RemoteExecError> {
            self.bytes_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self.last_bytes_call.lock().unwrap() = Some((remote_command.to_string(), stdin));
            self.run_bytes_out
                .lock()
                .unwrap()
                .take()
                .expect("run_bytes_out not scripted")
        }
    }

    #[tokio::test]
    async fn default_run_to_file_writes_and_caps() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("blob");
        let fake = FakeExec::with_bytes_ok(b"0123456789".to_vec());
        assert_eq!(fake.run_to_file("cmd", &dest, 10).await.unwrap(), 10);
        assert_eq!(std::fs::read(&dest).unwrap(), b"0123456789");
        let fake = FakeExec::with_bytes_ok(b"0123456789".to_vec());
        assert!(matches!(
            fake.run_to_file("cmd", &dest, 9).await,
            Err(RemoteExecError::TooLarge(9))
        ));
    }

    /// A `/bin/sh -c <script>` command, standing in for the `ssh` child.
    fn sh(script: &str) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[tokio::test]
    async fn stream_to_file_streams_exactly_up_to_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("blob");
        // 200_000 bytes spans several 64 KiB reads.
        let n = SshExec::stream_to_file(
            sh("head -c 200000 /dev/zero"),
            &dest,
            200_000,
            SSH_PULL_IDLE_TIMEOUT,
            "h",
        )
        .await
        .unwrap();
        assert_eq!(n, 200_000);
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), 200_000);
    }

    #[tokio::test]
    async fn stream_to_file_kills_the_child_once_the_cap_is_exceeded() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("blob");
        let pid_file = tmp.path().join("pid");
        // `yes` never ends on its own: only the kill can stop it. `exec` keeps
        // the recorded pid the child's pid.
        let script = format!("echo $$ > {}; exec yes", pid_file.display());
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            SshExec::stream_to_file(sh(&script), &dest, 1000, SSH_PULL_IDLE_TIMEOUT, "h"),
        )
        .await
        .expect("an over-cap stream must stop promptly, not run to completion");
        assert!(
            matches!(res, Err(RemoteExecError::TooLarge(1000))),
            "{res:?}"
        );
        // Only in-cap chunks reach the file; the over-cap chunk is dropped.
        assert!(std::fs::metadata(&dest).unwrap().len() <= 1000);
        // ...and the child really is gone, not merely abandoned.
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        let mut alive = true;
        for _ in 0..100 {
            let st = tokio::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap();
            if !st.success() {
                alive = false;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!alive, "the over-cap child (pid {pid}) was not killed");
    }

    #[tokio::test]
    async fn stream_to_file_reports_a_nonzero_exit_with_its_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("blob");
        let res = SshExec::stream_to_file(
            sh("echo boom >&2; exit 3"),
            &dest,
            1000,
            SSH_PULL_IDLE_TIMEOUT,
            "h",
        )
        .await;
        match res {
            Err(RemoteExecError::NonZero { code, stderr }) => {
                assert_eq!(code, Some(3));
                assert!(stderr.contains("boom"), "{stderr}");
            }
            other => panic!("expected NonZero, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_to_file_fails_before_spawning_when_dest_is_unwritable() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("no-such-dir").join("blob");
        // The command would leave a marker if it ever ran.
        let marker = tmp.path().join("ran");
        let script = format!("touch {}", marker.display());
        let res =
            SshExec::stream_to_file(sh(&script), &dest, 1000, SSH_PULL_IDLE_TIMEOUT, "h").await;
        // The failure is on the coordinator's side, not the host's.
        assert!(matches!(res, Err(RemoteExecError::LocalIo(_))), "{res:?}");
        assert!(!marker.exists(), "no child may be spawned for a bad dest");
    }

    #[tokio::test]
    async fn stream_to_file_kills_a_silent_child_after_the_idle_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("blob");
        let pid_file = tmp.path().join("pid");
        // Writes a little, then goes silent far longer than the injected
        // bound. `exec` keeps the recorded pid the sleeper's pid.
        let script = format!(
            "echo $$ > {}; printf abc; exec sleep 60",
            pid_file.display()
        );
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            SshExec::stream_to_file(
                sh(&script),
                &dest,
                1000,
                std::time::Duration::from_millis(1000),
                "slow-host",
            ),
        )
        .await
        .expect("a silent stream must hit the idle bound, not wait for the child");
        match res {
            Err(RemoteExecError::Idle(m)) => {
                assert!(m.contains("no data from slow-host for"), "{m}")
            }
            other => panic!("expected Idle, got {other:?}"),
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        // The bytes that did arrive were written before the stall.
        assert_eq!(std::fs::read(&dest).unwrap(), b"abc");
        // ...and the silent child is killed, not abandoned.
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        let mut alive = true;
        for _ in 0..100 {
            let st = tokio::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap();
            if !st.success() {
                alive = false;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!alive, "the silent child (pid {pid}) was not killed");
    }

    #[tokio::test]
    async fn stream_to_file_bounds_the_exit_wait_after_stdout_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("blob");
        let pid_file = tmp.path().join("pid");
        // Sends a little, closes its stdout (the reader sees a clean EOF),
        // then lives on far longer than the injected bound.
        let script = format!(
            "echo $$ > {}; printf abc; exec 1>&-; exec sleep 60",
            pid_file.display()
        );
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            SshExec::stream_to_file(
                sh(&script),
                &dest,
                1000,
                std::time::Duration::from_millis(1000),
                "lingering-host",
            ),
        )
        .await
        .expect("a lingering child must hit the bound, not be waited on");
        match res {
            Err(RemoteExecError::Idle(m)) => {
                assert!(m.contains("lingering-host did not finish within"), "{m}")
            }
            other => panic!("expected Idle, got {other:?}"),
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        assert_eq!(std::fs::read(&dest).unwrap(), b"abc");
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        let mut alive = true;
        for _ in 0..100 {
            let st = tokio::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap();
            if !st.success() {
                alive = false;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!alive, "the lingering child (pid {pid}) was not killed");
    }

    #[test]
    fn map_remote_err_maps_every_run_to_file_failure() {
        assert!(matches!(
            map_remote_err(RemoteExecError::TooLarge(7)),
            HostConnectorError::Invalid(m) if m.contains('7')
        ));
        assert!(matches!(
            map_remote_err(RemoteExecError::LocalIo("disk full".into())),
            HostConnectorError::Invalid(m) if m == "local write failed: disk full"
        ));
        assert!(matches!(
            map_remote_err(RemoteExecError::Idle("no data from h for 60s".into())),
            HostConnectorError::Unreachable(m) if m == "no data from h for 60s"
        ));
        assert!(matches!(
            map_remote_err(RemoteExecError::Spawn("no route".into())),
            HostConnectorError::Unreachable(_)
        ));
        assert!(matches!(
            map_remote_err(RemoteExecError::NonZero {
                code: Some(2),
                stderr: "x".into()
            }),
            HostConnectorError::Remote(2, _)
        ));
    }

    #[tokio::test]
    async fn default_run_to_file_reports_a_local_write_failure_as_local_io() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("no-such-dir").join("blob");
        let fake = FakeExec::with_bytes_ok(b"abc".to_vec());
        let res = fake.run_to_file("cmd", &dest, 10).await;
        assert!(matches!(res, Err(RemoteExecError::LocalIo(_))), "{res:?}");
    }

    #[tokio::test]
    async fn pull_finding_artifact_runs_the_hidden_helper_once() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(b"blob".to_vec()));
        let (conn, _store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let dest = tmp.path().join("pulled");
        let sha = "ab".repeat(32);
        conn.pull_finding_artifact(&sha, &dest, 4).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"blob");
        let (cmd, _stdin) = fake.last_bytes_call.lock().unwrap().clone().unwrap();
        assert_eq!(cmd, format!("'rupu' '__findings' 'artifact' '{sha}'"));
        // Exactly one exec call for the pull: no probe, no retry, no second
        // channel (never burst connections at a host).
        let exec_calls = |f: &FakeExec| {
            f.bytes_calls.load(std::sync::atomic::Ordering::SeqCst)
                + f.commands.lock().unwrap().len()
        };
        assert_eq!(exec_calls(&fake), 1);
        // A refused digest adds none.
        assert!(conn.pull_finding_artifact("nope", &dest, 4).await.is_err());
        assert_eq!(exec_calls(&fake), 1);
    }

    #[tokio::test]
    async fn pull_finding_artifact_refuses_a_bad_sha_before_any_ssh() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(b"blob".to_vec()));
        let (conn, _store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let dest = tmp.path().join("pulled");
        for bad in ["", "../etc/passwd", "AB", &"AB".repeat(32)] {
            let err = conn.pull_finding_artifact(bad, &dest, 4).await.unwrap_err();
            assert!(
                matches!(err, HostConnectorError::Invalid(_)),
                "{bad:?}: {err:?}"
            );
        }
        assert!(
            fake.last_bytes_call.lock().unwrap().is_none(),
            "a malformed digest must not cost the host an ssh invocation"
        );
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn pull_finding_artifact_maps_remote_failures() {
        let sha = "ab".repeat(32);
        // An older rupu without `__findings` fails with clap's error (this is
        // clap 4's wording, tip included): an actionable Unsupported naming
        // the host, not the raw clap text.
        let fake = std::sync::Arc::new(FakeExec::with_bytes_err(RemoteExecError::NonZero {
            code: Some(2),
            stderr: "error: unrecognized subcommand '__findings'\n\n  tip: a similar \
                     subcommand exists: 'findings'\n\nUsage: rupu [OPTIONS] <COMMAND>\n\n\
                     For more information, try '--help'.\n"
                .into(),
        }));
        let (conn, _store, tmp) = make_conn(fake);
        let err = conn
            .pull_finding_artifact(&sha, &tmp.path().join("p"), 4)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m)
                if m == "host host_abc runs a rupu without artifact pulls; upgrade rupu there"),
            "{err:?}"
        );
        // The helper's own refusal (the blob is not in that host's store)
        // keeps its reason.
        let fake = std::sync::Arc::new(FakeExec::with_bytes_err(RemoteExecError::NonZero {
            code: Some(1),
            stderr: format!("error: artifact {sha} is not in this host's store"),
        }));
        let (conn, _store, tmp) = make_conn(fake);
        let err = conn
            .pull_finding_artifact(&sha, &tmp.path().join("p"), 4)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Remote(1, m) if m.contains("not in this host's store")),
            "{err:?}"
        );
        // More bytes than recorded: refused as Invalid.
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(b"too many".to_vec()));
        let (conn, _store, tmp) = make_conn(fake);
        let err = conn
            .pull_finding_artifact(&sha, &tmp.path().join("p"), 3)
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Invalid(_)), "{err:?}");
    }

    fn make_conn<E: RemoteExec + 'static>(
        fake: std::sync::Arc<E>,
    ) -> (
        SshHostConnector,
        std::sync::Arc<rupu_orchestrator::RunStore>,
        tempfile::TempDir,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let run_store =
            std::sync::Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let mirror = std::sync::Arc::new(crate::node::NodeMirror::new(std::sync::Arc::clone(
            &run_store,
        )));
        let exec: std::sync::Arc<dyn RemoteExec> = fake;
        let conn =
            SshHostConnector::new("host_abc", exec, mirror, std::sync::Arc::clone(&run_store));
        (conn, run_store, tmp)
    }

    // ── Listing cache (spec 2026-10-01 §7.2) ─────────────────────────────────

    /// Answers every listing with one run row (or fails), recording each
    /// remote command so tests can count how many actually ran.
    struct ListingExec {
        commands: std::sync::Mutex<Vec<String>>,
        fail: std::sync::atomic::AtomicBool,
        delay: std::time::Duration,
    }

    impl ListingExec {
        fn new(delay_ms: u64) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                commands: Default::default(),
                fail: Default::default(),
                delay: std::time::Duration::from_millis(delay_ms),
            })
        }
        fn count(&self, needle: &str) -> usize {
            self.commands
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.contains(needle))
                .count()
        }
    }

    #[async_trait::async_trait]
    impl RemoteExec for ListingExec {
        async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
            self.commands.lock().unwrap().push(remote.to_string());
            tokio::time::sleep(self.delay).await;
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(RemoteOutput {
                    stdout: String::new(),
                    stderr: "ssh: connect to host host-a port 22: Operation timed out".into(),
                    success: false,
                });
            }
            Ok(RemoteOutput {
                stdout: r#"{"rows":[{"id":"run_1","workflow_name":"wf","status":"completed","started_at":"2026-09-01T00:00:00Z","trigger":"manual"}]}"#.into(),
                stderr: String::new(),
                success: true,
            })
        }
        fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
            unimplemented!("not used by the listing-cache tests")
        }
        async fn run_bytes(
            &self,
            _c: &str,
            _s: Option<Vec<u8>>,
        ) -> Result<Vec<u8>, RemoteExecError> {
            unimplemented!("not used by the listing-cache tests")
        }
    }

    fn all_runs() -> RunListQuery {
        RunListQuery {
            kind: RunKind::All,
            offset: 0,
            limit: 20,
            lifecycle: None,
        }
    }

    const RUN_LIST: &str = "'run' 'list'";
    const AUTOFLOW_HISTORY: &str = "'autoflow' 'history'";
    const SESSION_LIST: &str = "'session' 'list'";

    #[tokio::test]
    async fn concurrent_list_runs_share_one_remote_listing() {
        let exec = ListingExec::new(30);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        let (a, b) = tokio::join!(conn.list_runs(all_runs()), conn.list_runs(all_runs()));
        a.unwrap();
        b.unwrap();
        assert_eq!(exec.count(RUN_LIST), 1);
    }

    #[tokio::test]
    async fn list_runs_and_dashboard_summary_share_the_run_list() {
        let exec = ListingExec::new(0);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        conn.list_runs(all_runs()).await.unwrap();
        conn.dashboard_summary(crate::host::dashboard_summary::DashboardRange::Days30)
            .await
            .unwrap();
        assert_eq!(exec.count(RUN_LIST), 1);
    }

    #[tokio::test]
    async fn autoflow_cycles_and_events_share_one_history_listing() {
        let exec = ListingExec::new(0);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        conn.list_autoflow_runs().await.unwrap();
        conn.list_autoflow_events().await.unwrap();
        assert_eq!(exec.count(AUTOFLOW_HISTORY), 1);
    }

    #[tokio::test]
    async fn a_failed_listing_is_not_cached() {
        let exec = ListingExec::new(0);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        exec.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(conn.list_runs(all_runs()).await.is_err());
        exec.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        conn.list_runs(all_runs()).await.unwrap();
        assert_eq!(exec.count(RUN_LIST), 2);
    }

    #[tokio::test]
    async fn session_scopes_are_cached_separately() {
        let exec = ListingExec::new(0);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        conn.list_sessions(Some("active")).await.unwrap();
        conn.list_sessions(Some("active")).await.unwrap();
        conn.list_sessions(Some("archived")).await.unwrap();
        assert_eq!(exec.count(SESSION_LIST), 2);
    }

    /// Records whether each remote command went through `run` or
    /// `run_cancellable`, and answers every command with one run row.
    #[derive(Default)]
    struct ModeExec {
        calls: std::sync::Mutex<Vec<(&'static str, String)>>,
    }

    impl ModeExec {
        fn count(&self, method: &str, needle: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, c)| *m == method && c.contains(needle))
                .count()
        }
        fn answer() -> RemoteOutput {
            RemoteOutput {
                stdout: r#"{"rows":[{"id":"run_1","status":"completed","started_at":"2026-09-01T00:00:00Z","trigger":"manual"}]}"#.into(),
                stderr: String::new(),
                success: true,
            }
        }
    }

    #[async_trait::async_trait]
    impl RemoteExec for ModeExec {
        async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
            self.calls.lock().unwrap().push(("run", remote.to_string()));
            Ok(Self::answer())
        }
        async fn run_cancellable(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
            self.calls
                .lock()
                .unwrap()
                .push(("run_cancellable", remote.to_string()));
            Ok(Self::answer())
        }
        fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
            unimplemented!("not used by this test")
        }
        async fn run_bytes(
            &self,
            _c: &str,
            _s: Option<Vec<u8>>,
        ) -> Result<Vec<u8>, RemoteExecError> {
            unimplemented!("not used by this test")
        }
    }

    /// The cached listings run through `run_cancellable` (so an abandoned
    /// listing's `ssh` child is killed); everything else keeps `run`, so a
    /// dropped caller never cuts a mutation short.
    #[tokio::test]
    async fn cached_listings_use_run_cancellable_and_everything_else_run() {
        let exec = std::sync::Arc::new(ModeExec::default());
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        conn.list_runs(all_runs()).await.unwrap();
        conn.list_sessions(None).await.unwrap();
        conn.list_autoflow_runs().await.unwrap();
        assert_eq!(exec.count("run_cancellable", RUN_LIST), 1);
        assert_eq!(exec.count("run_cancellable", SESSION_LIST), 1);
        assert_eq!(exec.count("run_cancellable", AUTOFLOW_HISTORY), 1);
        assert_eq!(exec.count("run", ""), 0, "no listing went through run");

        let _ = conn.get_run("run_1").await;
        let _ = conn.archive_run("run_1").await;
        assert_eq!(exec.count("run", "'run' 'show'"), 1);
        assert_eq!(exec.count("run", "'archive-run'"), 1);
        assert_eq!(
            exec.count("run_cancellable", ""),
            3,
            "only the three listings were cancellable"
        );
    }

    /// A hung host's listing is abandoned at the cache's in-flight bound and
    /// reads as offline (`Unreachable`), not as an old rupu (`Unsupported`).
    #[tokio::test(start_paused = true)]
    async fn a_hung_listing_times_out_as_unreachable() {
        let exec = ListingExec::new(
            (crate::host::listing_cache::LISTING_MAX_INFLIGHT + std::time::Duration::from_secs(30))
                .as_millis() as u64,
        );
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        let err = conn.list_runs(all_runs()).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unreachable(m) if m == "listing took longer than 60s"),
            "{err}"
        );
        assert_eq!(exec.count(RUN_LIST), 1);
    }

    #[tokio::test]
    async fn every_mutation_clears_the_listing_cache() {
        let exec = ListingExec::new(0);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        let mut expected = 1;
        conn.list_runs(all_runs()).await.unwrap();
        assert_eq!(exec.count(RUN_LIST), expected);

        // Each mutation, followed by a listing that must hit the remote again.
        macro_rules! after {
            ($label:literal, $call:expr) => {{
                let _ = $call.await;
                conn.list_runs(all_runs()).await.unwrap();
                expected += 1;
                assert_eq!(
                    exec.count(RUN_LIST),
                    expected,
                    "{} must clear the cache",
                    $label
                );
            }};
        }
        after!("approve_run", conn.approve_run("run_1", ""));
        after!("reject_run", conn.reject_run("run_1", None));
        after!("cancel_run", conn.cancel_run("run_1"));
        after!("pause_run", conn.pause_run("run_1"));
        after!("resume_run", conn.resume_run("run_1"));
        after!("archive_run", conn.archive_run("run_1"));
        after!("restore_run", conn.restore_run("run_1"));
        after!("delete_run", conn.delete_run("run_1"));
        after!("archive_session", conn.archive_session("ses_1"));
        after!("restore_session", conn.restore_session("ses_1"));
        after!("delete_session", conn.delete_session("ses_1"));
        // `transcript list` is cached too (`list_agent_runs`), so the
        // transcript mutations must clear it as well.
        after!(
            "archive_transcript",
            conn.archive_transcript("run_1", false)
        );
        after!("delete_transcript", conn.delete_transcript("run_1", false));
    }

    /// `list_runs` / `dashboard_summary` used to report EVERY `run list`
    /// failure as `Unsupported` ("host may predate the command"). That
    /// included a host that is simply down, which then rendered as
    /// "unavailable" (501 → retried only on manual Refresh) instead of
    /// offline. Only a failure in the remote rupu itself means "too old".
    #[tokio::test]
    async fn list_runs_reports_a_down_host_as_unreachable_not_unsupported() {
        let exec = ListingExec::new(0);
        exec.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
        let err = conn.list_runs(all_runs()).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Unreachable(_)), "{err}");
        let err = conn
            .dashboard_summary(crate::host::dashboard_summary::DashboardRange::Days30)
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Unreachable(_)), "{err}");
    }

    /// A dead host is unreachable on EVERY per-host read (a 502, shown
    /// "offline", through `host_read_error` / `host_list_error`), never a
    /// host that predates the command (a 501, "upgrade rupu there") —
    /// `docs/cp-api.md`'s status table, which the detail reads broke.
    #[tokio::test]
    async fn a_down_host_is_unreachable_on_every_read() {
        let stderr = "ssh: connect to host 192.0.2.1 port 22: Operation timed out";
        let fake = std::sync::Arc::new(FakeExec::offline(stderr));
        let (conn, _store, _tmp) = make_conn(fake);
        let errs = [
            ("get_run", conn.get_run("run_x").await.unwrap_err()),
            ("get_session", conn.get_session("ses_x").await.unwrap_err()),
            (
                "session_runs",
                conn.session_runs("ses_x").await.unwrap_err(),
            ),
            (
                "session_usage_timeline",
                conn.session_usage_timeline("ses_x").await.unwrap_err(),
            ),
            ("run_netflow", conn.run_netflow("run_x").await.unwrap_err()),
            ("list_sessions", conn.list_sessions(None).await.unwrap_err()),
            ("list_agent_runs", conn.list_agent_runs().await.unwrap_err()),
            (
                "usage_rollup",
                conn.usage_rollup("2026-01-01", "2026-01-02", "model")
                    .await
                    .unwrap_err(),
            ),
        ];
        for (what, err) in errs {
            assert!(
                matches!(&err, HostConnectorError::Unreachable(m) if m.contains("Operation timed out")),
                "{what}: {err}"
            );
        }
    }

    /// A remote rupu that ran and exited nonzero has answered: that is a
    /// remote error, never "host unreachable", which sends an operator to
    /// the network instead of the binary.
    #[tokio::test]
    async fn a_remote_rupu_failure_on_a_listing_is_a_remote_error_not_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline(
            "error: unrecognized subcommand 'transcript'",
        ));
        let (conn, _store, _tmp) = make_conn(fake);
        let err = conn.list_agent_runs().await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Remote(_, m) if m.contains("unrecognized subcommand")),
            "{err}"
        );
    }

    /// An `Unreachable` that is not a nonzero exit — a spawn failure, the
    /// listing cache's own bound — is a host that is down, whatever its
    /// wording: `run_list_failure` no longer re-reads the transport markers.
    #[test]
    fn run_list_failure_keeps_an_unreachable_without_a_transport_phrase() {
        let err = run_list_failure(
            "host_abc",
            HostConnectorError::Unreachable("no data from host_abc for 60s".into()),
        );
        assert!(
            matches!(&err, HostConnectorError::Unreachable(m) if m == "no data from host_abc for 60s"),
            "{err}"
        );
    }

    /// A remote rupu too old for `run show` is unsupported, in its own
    /// words: neither "remote error 0" nor "host unreachable" reaches the
    /// operator.
    #[tokio::test]
    async fn get_run_reports_an_old_host_in_the_remotes_own_words() {
        let fake = std::sync::Arc::new(FakeExec::offline("error: unrecognized subcommand 'show'"));
        let (conn, _store, _tmp) = make_conn(fake);
        let err = conn.get_run("run_x").await.unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(err, HostConnectorError::Unsupported(_)),
            "{message}"
        );
        assert!(
            message.contains("unrecognized subcommand 'show'"),
            "{message}"
        );
        assert!(!message.contains("remote error 0"), "{message}");
        assert!(!message.contains("host unreachable"), "{message}");
    }

    #[tokio::test]
    async fn list_runs_still_reports_an_old_remote_rupu_as_unsupported() {
        let fake = std::sync::Arc::new(FakeExec::offline("error: agent 'list' not found"));
        let (conn, _store, _tmp) = make_conn(fake);
        let err = conn.list_runs(all_runs()).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Unsupported(_)), "{err}");
    }

    /// A remote `run list` that fails on a remote advertising `run.list`
    /// (here: the remote's own unreadable customer assignment; the command's
    /// feature check printed its marker) reports that error, not "does not
    /// support `rupu run list`" — whatever the error's wording.
    #[tokio::test]
    async fn list_runs_reports_any_other_remote_failure_as_is() {
        let msg = format!(
            "error: the customer assignment of workspace ws_1 cannot be read: \
             Is a directory; repair or remove `workspaces/ws_1.customer`; \
             the agent list was not found\n{RUN_LIST_SUPPORTED}\n"
        );
        let fake = std::sync::Arc::new(FakeExec::offline(&msg));
        let (conn, _store, _tmp) = make_conn(fake);
        let err = conn.list_runs(all_runs()).await.unwrap_err();
        // `Invalid` → 501 "unavailable: <the remote's reason>", not offline.
        assert!(
            matches!(&err, HostConnectorError::Invalid(m) if m.contains("ws_1.customer")),
            "{err}"
        );
        assert!(!err.to_string().contains("does not support"), "{err}");
        assert!(!err.to_string().contains(RUN_LIST_SUPPORTED), "{err}");
        assert_eq!(
            crate::api::runs::host_list_error(err).0,
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
    }

    /// The marker proves the remote shell ran: a remote error whose text
    /// contains a transport phrase is still the remote's failure (`Invalid`),
    /// never an offline host.
    #[tokio::test]
    async fn the_capability_marker_wins_over_transport_phrases() {
        let msg =
            format!("error: fetch failed: broken pipe; connection refused\n{RUN_LIST_SUPPORTED}\n");
        let fake = std::sync::Arc::new(FakeExec::offline(&msg));
        let (conn, _store, _tmp) = make_conn(fake);
        let err = conn.list_runs(all_runs()).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Invalid(m) if m.contains("broken pipe")),
            "{err}"
        );
    }

    /// Without the marker, the same failure reads as a remote that predates
    /// `run list` — the classification is the capability, not the text.
    #[tokio::test]
    async fn list_runs_without_the_capability_is_unsupported_whatever_the_error() {
        let fake = std::sync::Arc::new(FakeExec::offline(
            "error: the customer assignment of workspace ws_1 cannot be read",
        ));
        let (conn, _store, _tmp) = make_conn(fake);
        let err = conn.list_runs(all_runs()).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Unsupported(_)), "{err}");
    }

    /// The run-list command's contract, through a real shell, against a fake
    /// remote `rupu`: a listing that succeeds never runs the feature check;
    /// one that fails prints the marker only when `rupu __features` lists
    /// `run.list`, and the listing's exit status survives either way.
    #[test]
    fn run_list_command_checks_the_capability_only_on_failure() {
        let report =
            serde_json::to_string(&crate::node::protocol::FeaturesReport::current()).unwrap();
        let old_clap = "echo \"error: unrecognized subcommand '__features'\" >&2; exit 2";
        // (why, `run list` body, `__features` body, exit ok, marker expected)
        let cases: [(&str, &str, String, bool, bool); 4] = [
            (
                "listing ok",
                "echo '{\"rows\":[]}'; exit 0",
                format!("echo '{report}'"),
                true,
                false,
            ),
            (
                "fails, advertises run.list",
                "echo 'error: boom' >&2; exit 1",
                format!("echo '{report}'"),
                false,
                true,
            ),
            (
                "fails, other features only",
                "echo 'error: boom' >&2; exit 1",
                r#"echo '{"features":["agent.findings_profile"]}'"#.to_string(),
                false,
                false,
            ),
            (
                "fails, predates __features",
                "echo 'error: boom' >&2; exit 1",
                old_clap.to_string(),
                false,
                false,
            ),
        ];
        for (why, list, features, ok, marker) in cases {
            use std::os::unix::fs::PermissionsExt;
            let bin = tempfile::tempdir().unwrap();
            let probed = bin.path().join("probed");
            let rupu = bin.path().join("rupu");
            std::fs::write(
                &rupu,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = __features ]; then touch '{}'; {features}; exit 0; fi\n{list}\n",
                    probed.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&rupu, std::fs::Permissions::from_mode(0o755)).unwrap();
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(run_list_command())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.path().display()))
                .output()
                .expect("the list shell itself must run");
            assert_eq!(out.status.success(), ok, "{why}: {out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.contains(RUN_LIST_SUPPORTED),
                marker,
                "{why}: {stderr}"
            );
            assert_eq!(probed.exists(), !ok, "{why}: feature check only on failure");
        }
    }

    #[tokio::test]
    async fn dashboard_summary_still_reports_an_old_remote_rupu_as_unsupported() {
        let fake = std::sync::Arc::new(FakeExec::offline("error: agent 'list' not found"));
        let (conn, _store, _tmp) = make_conn(fake);
        let err = conn
            .dashboard_summary(crate::host::dashboard_summary::DashboardRange::Days30)
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Unsupported(_)), "{err}");
    }

    #[test]
    fn ssh_transport_failures_are_told_apart_from_remote_cli_failures() {
        // Each marker is hit by at least one case that matches no OTHER
        // marker, so dropping any single marker fails this test.
        for stderr in [
            // `ssh: ` prefix
            "ssh: Could not resolve hostname host-a: nodename nor servname provided, or not known",
            // `ssh spawn failed` (the real inner message of a spawn error)
            "ssh spawn failed: No such file or directory",
            "connect to host host-a port 22: Connection refused",
            "connect to host host-a port 22: Connection timed out",
            "connect to host host-a port 22: Operation timed out",
            "connect to host host-a port 22: No route to host",
            "Connection closed by 10.0.0.9 port 22",
            "Connection reset by 10.0.0.9 port 22",
            "kex_exchange_identification: banner line contains invalid characters",
            "user@host-a: Permission denied (publickey).",
            "Host key verification failed.",
            // Mid-session drops.
            "Connection to host-a closed by remote host.",
            "Timeout, server host-a not responding.",
            "client_loop: send disconnect: Broken pipe",
            "Received disconnect from 10.0.0.9 port 22:2: Too many authentication failures",
            // The listing cache's in-flight bound.
            "listing took longer than 60s",
            // The real shape ssh prints for the common case.
            "ssh: connect to host host-a port 22: Connection refused",
        ] {
            assert!(is_ssh_transport_failure(stderr), "{stderr}");
        }
        for stderr in [
            "error: agent 'list' not found",
            "unrecognized subcommand 'show'",
            "run does not support `--format json` (supported: `table`)",
        ] {
            assert!(!is_ssh_transport_failure(stderr), "{stderr}");
        }
    }

    #[tokio::test]
    async fn list_sessions_shells_rupu_session_list_and_parses_rows() {
        struct StubExec {
            json: String,
            last_cmd: std::sync::Mutex<String>,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                *self.last_cmd.lock().unwrap() = remote.to_string();
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by list_sessions")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by list_sessions")
            }
        }

        let json = r#"{"kind":"session_list","version":1,"rows":[
            {"session_id":"ses_1","agent":"oracle-assessor","scope":"active","status":"idle"},
            {"session_id":"ses_2","agent":"rupuso","scope":"active","status":"failed"}
        ]}"#;
        let stub = std::sync::Arc::new(StubExec {
            json: json.into(),
            last_cmd: std::sync::Mutex::new(String::new()),
        });
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        // Active scope → shells `rupu session list --format json` (no --archived).
        let rows = conn.list_sessions(Some("active")).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["session_id"], "ses_1");
        let cmd = stub.last_cmd.lock().unwrap().clone();
        assert!(
            cmd.contains("session") && cmd.contains("list") && cmd.contains("json"),
            "cmd: {cmd}"
        );
        assert!(
            !cmd.contains("--archived"),
            "active scope must not pass --archived: {cmd}"
        );

        // Archived scope → adds --archived.
        conn.list_sessions(Some("archived")).await.unwrap();
        assert!(stub.last_cmd.lock().unwrap().contains("--archived"));
    }

    /// `rupu session show` reports an absent session as "unknown session:
    /// <id>", not "not found". Matching only the latter would report a
    /// genuinely-missing session as "this host cannot answer" (500) instead
    /// of a 404.
    #[tokio::test]
    async fn get_session_maps_the_cli_unknown_session_message_to_not_found() {
        let fake = std::sync::Arc::new(FakeExec::offline("unknown session: ses_gone"));
        let (conn, _store, _tmp) = make_conn(fake);

        let err = conn.get_session("ses_gone").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn run_netflow_shells_the_remote_command_and_carries_dropped() {
        struct StubExec {
            json: String,
            last_cmd: std::sync::Mutex<String>,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                *self.last_cmd.lock().unwrap() = remote.to_string();
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by run_netflow")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by run_netflow")
            }
        }

        let json = r#"{"kind":"netflow_show","version":1,"dropped_total":7,"rows":[
            {"host":"api.anthropic.com"},{"host":"api.github.com"}
        ]}"#;
        let stub = std::sync::Arc::new(StubExec {
            json: json.into(),
            last_cmd: std::sync::Mutex::new(String::new()),
        });
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        let v = conn.run_netflow("run_a").await.unwrap();

        assert_eq!(v["flows"].as_array().unwrap().len(), 2);
        assert_eq!(
            v["dropped_total"], 7,
            "a dropped record is data the sink lost; the count must survive"
        );
        let cmd = stub.last_cmd.lock().unwrap().clone();
        assert!(
            cmd.contains("netflow") && cmd.contains("show") && cmd.contains("run_a"),
            "cmd: {cmd}"
        );
    }

    /// A run with no ledger reports an empty set, and a host that cannot
    /// answer at all reports Unsupported — the two must not look alike.
    #[tokio::test]
    async fn run_netflow_maps_an_old_host_to_unsupported() {
        let fake = std::sync::Arc::new(FakeExec::offline("unrecognized subcommand 'show'"));
        let (conn, _store, _tmp) = make_conn(fake);

        let err = conn.run_netflow("run_a").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unsupported(_)),
            "expected Unsupported, got {err:?}"
        );
    }

    #[tokio::test]
    async fn session_usage_timeline_shells_the_remote_command_once() {
        struct StubExec {
            json: String,
            calls: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                self.calls.lock().unwrap().push(remote.to_string());
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by session_usage_timeline")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by session_usage_timeline")
            }
        }

        let json = r#"{"kind":"session_usage_timeline","version":1,"rows":[
            {"turn":1,"label":"run_a","tokens_in":10,"tokens_out":20,"tokens_cached":0},
            {"turn":2,"label":"run_a","tokens_in":5,"tokens_out":7,"tokens_cached":0}
        ]}"#;
        let stub = std::sync::Arc::new(StubExec {
            json: json.into(),
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        let series = conn.session_usage_timeline("ses_1").await.unwrap();

        assert_eq!(series.as_array().unwrap().len(), 2);
        assert_eq!(series[1]["label"], "run_a");
        let calls = stub.calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "the series is computed remotely in ONE round trip, not one per run"
        );
        assert!(
            calls[0].contains("usage-timeline") && calls[0].contains("ses_1"),
            "cmd: {}",
            calls[0]
        );
    }

    /// Caught live against a real host running the CURRENT binary: the
    /// remote ran `session usage-timeline`, said "unknown session: <id>",
    /// and the CP reported "remote host does not support `rupu session
    /// usage-timeline`" — false, and it sends an operator to upgrade a host
    /// that is already up to date. An absent session is a 404.
    #[tokio::test]
    async fn session_usage_timeline_maps_an_absent_session_to_not_found() {
        let fake = std::sync::Arc::new(FakeExec::offline("[error] unknown session: ses_gone"));
        let (conn, _store, _tmp) = make_conn(fake);

        let err = conn.session_usage_timeline("ses_gone").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
    }

    /// The two conditions are ANDed deliberately: a generic failure that
    /// happens to contain the phrase is not a statement about THIS session,
    /// and must not be laundered into a 404.
    #[test]
    fn says_session_absent_requires_both_the_phrase_and_the_id() {
        assert!(SshHostConnector::says_session_absent(
            "[error] unknown session: ses_1",
            "ses_1"
        ));
        assert!(SshHostConnector::says_session_absent(
            "not found: ses_1",
            "ses_1"
        ));
        assert!(
            !SshHostConnector::says_session_absent("unknown session: ses_other", "ses_1"),
            "a different session's absence says nothing about this one"
        );
        assert!(
            !SshHostConnector::says_session_absent("permission denied for ses_1", "ses_1"),
            "an unrelated failure must not become a 404"
        );
    }

    /// A host whose `rupu` predates `session usage-timeline` must say so,
    /// not report an empty chart as if the session had no turns.
    /// A host that ANSWERED and rejected the command is not an unreachable
    /// host: `nonzero_exit` keeps the remote's own words as `Remote(0, _)`,
    /// and the reported reason must carry neither that variant's "remote
    /// error 0:" nor "host unreachable:" — the latter would point an
    /// operator at the network instead of at the out-of-date binary.
    #[tokio::test]
    async fn an_old_hosts_reason_does_not_claim_the_host_is_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline(
            "error: unrecognized subcommand 'usage-timeline'",
        ));
        let (conn, _store, _tmp) = make_conn(fake);

        let err = conn.session_usage_timeline("ses_1").await.unwrap_err();
        let message = err.to_string();

        assert!(
            message.contains("unrecognized subcommand"),
            "the remote's own words must survive: {message}"
        );
        assert!(
            !message.contains("host unreachable"),
            "the host answered; do not call it unreachable: {message}"
        );
    }

    #[tokio::test]
    async fn session_usage_timeline_maps_an_old_host_to_unsupported() {
        let fake = std::sync::Arc::new(FakeExec::offline("unrecognized subcommand"));
        let (conn, _store, _tmp) = make_conn(fake);

        let err = conn.session_usage_timeline("ses_1").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unsupported(_)),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn session_item_to_api_shape_renames_cli_labels_and_lifts_runs_out() {
        // The CLI report labels for a human table (`agent`, `provider`); the
        // API labels for the web client. A silent drift here renders a
        // remote session's detail page with blank fields and no error.
        let item = serde_json::json!({
            "session_id": "ses_1",
            "agent": "scout",
            "provider": "anthropic",
            "model": "opus",
            "scope": "archived",
            "runs": [{"run_id": "run_a"}],
        });

        let v = session_item_to_api_shape(&item);

        assert_eq!(v["agent_name"], "scout", "agent -> agent_name");
        assert_eq!(v["provider_name"], "anthropic", "provider -> provider_name");
        assert!(v.get("agent").is_none(), "old label must not linger");
        assert_eq!(v["model"], "opus", "untouched keys pass through");
        assert_eq!(v["scope"], "archived", "scope is carried, not defaulted");
        assert!(
            v.get("runs").is_none(),
            "runs belong to the session_runs surface, not the detail body"
        );
    }

    #[test]
    fn session_item_to_api_shape_defaults_a_missing_scope_to_active() {
        let v = session_item_to_api_shape(&serde_json::json!({ "session_id": "ses_2" }));
        assert_eq!(v["scope"], "active");
    }

    #[tokio::test]
    async fn get_session_shells_rupu_session_show_and_returns_the_item() {
        struct StubExec {
            json: String,
            last_cmd: std::sync::Mutex<String>,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                *self.last_cmd.lock().unwrap() = remote.to_string();
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by get_session")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by get_session")
            }
        }

        let json = r#"{"kind":"session_show","version":1,"item":{
            "session_id":"ses_1","agent":"scout","scope":"active","status":"idle",
            "provider":"anthropic","model":"opus","total_turns":3,
            "total_tokens_in":10,"total_tokens_out":20,
            "created_at":"2026-09-01T00:00:00Z","updated_at":"2026-09-01T01:00:00Z",
            "runs":[{"run_id":"run_a","transcript_path":"/t/run_a.jsonl"}]
        }}"#;
        let stub = std::sync::Arc::new(StubExec {
            json: json.into(),
            last_cmd: std::sync::Mutex::new(String::new()),
        });
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        let detail = conn.get_session("ses_1").await.unwrap();
        assert_eq!(detail["session_id"], "ses_1");
        assert_eq!(detail["agent_name"], "scout", "returned in API shape");
        assert!(
            detail.get("usage").is_none(),
            "this connector carries no pricing; the caller prices the session"
        );

        // The same report also answers `session_runs` — no extra round trip.
        let runs = conn.session_runs("ses_1").await.unwrap();
        assert_eq!(runs[0]["run_id"], "run_a");

        let cmd = stub.last_cmd.lock().unwrap().clone();
        assert!(
            cmd.contains("session") && cmd.contains("show") && cmd.contains("ses_1"),
            "cmd: {cmd}"
        );
    }

    /// A remote whose `rupu` predates `session show --format json` must be
    /// reported as unable to answer — never as "the session does not exist",
    /// which would render an empty page as if it were the truth.
    #[tokio::test]
    async fn get_session_maps_an_old_host_to_unsupported_not_not_found() {
        let fake = std::sync::Arc::new(FakeExec::offline("unrecognized subcommand 'show'"));
        let (conn, _store, _tmp) = make_conn(fake);

        let err = conn.get_session("ses_missing").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unsupported(_)),
            "expected Unsupported, got {err:?}"
        );
    }

    #[tokio::test]
    async fn list_runs_shells_rupu_run_list_not_the_mirror() {
        struct StubExec {
            json: String,
            last_cmd: std::sync::Mutex<String>,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                *self.last_cmd.lock().unwrap() = remote.to_string();
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by list_runs")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by list_runs")
            }
        }

        // RunListRow-shaped stub (the CLI's real `run list --format json`
        // contract, since Task 5) — `id`, `usage`, `turns`, `duration_ms`,
        // not the old lossy mapper's shape.
        let json = r#"{"kind":"run_list","version":1,"rows":[
            {"id":"run_a","workflow_name":"nightly","status":"completed",
             "started_at":"2026-07-16T14:02:11Z","finished_at":"2026-07-16T14:09:02Z",
             "trigger":"cron",
             "usage":{"input_tokens":100,"output_tokens":50,"cached_tokens":0,
                      "total_tokens":150,"cost_usd":0.01,"priced":true,"runs":1},
             "turns":3,"duration_ms":410000}
        ],"summary":{"count":1,"limit":10000,"status_filter":null}}"#;
        let stub = std::sync::Arc::new(StubExec {
            json: json.into(),
            last_cmd: std::sync::Mutex::new(String::new()),
        });
        // The mirror is EMPTY — this is the point. Before the fix, list_runs
        // read the mirror and would return zero rows here.
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        let rows = conn
            .list_runs(RunListQuery {
                kind: RunKind::All,
                offset: 0,
                limit: 100,
                lifecycle: None,
            })
            .await
            .unwrap();

        assert_eq!(
            rows.len(),
            1,
            "must return the CLI's row, not the empty mirror"
        );
        assert_eq!(rows[0]["id"], "run_a");
        assert_eq!(
            rows[0]["trigger"], "cron",
            "trigger must survive — cycle grouping depends on it"
        );

        let cmd = stub.last_cmd.lock().unwrap().clone();
        assert!(
            cmd.contains("run") && cmd.contains("list") && cmd.contains("json"),
            "must shell `rupu run list --format json`: {cmd}"
        );
    }

    #[tokio::test]
    async fn list_runs_rows_carry_usage_and_turns() {
        // The web UI reads r.usage.input_tokens UNGUARDED and App.tsx has a
        // single top-level ErrorBoundary — a row without `usage` blanks the
        // whole app. These fields are not optional. Regression test for the
        // deleted `run_list_row_to_wire` mapper, which omitted them.
        struct StubExec {
            json: String,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, _remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by list_runs")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by list_runs")
            }
        }

        let json = r#"{"kind":"run_list","version":1,"rows":[
            {"id":"run_b","workflow_name":"deploy","status":"completed",
             "started_at":"2026-07-16T09:00:00Z","finished_at":"2026-07-16T09:05:00Z",
             "trigger":"manual",
             "usage":{"input_tokens":1200,"output_tokens":800,"cached_tokens":100,
                      "total_tokens":2000,"cost_usd":5.25,"priced":true,"runs":1},
             "turns":7,"duration_ms":300000}
        ],"summary":{"count":1,"limit":10000,"status_filter":null}}"#;
        let stub = std::sync::Arc::new(StubExec { json: json.into() });
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        let rows = conn
            .list_runs(RunListQuery {
                kind: RunKind::All,
                offset: 0,
                limit: 100,
                lifecycle: None,
            })
            .await
            .unwrap();

        assert_eq!(rows.len(), 1);
        assert!(
            !rows[0]["usage"].is_null(),
            "usage must be present, not null/missing: {:?}",
            rows[0]
        );
        assert_eq!(rows[0]["usage"]["input_tokens"], 1200);
        assert_eq!(
            rows[0]["turns"], 7,
            "turns must be present and non-zero: {:?}",
            rows[0]
        );
        assert_eq!(rows[0]["duration_ms"], 300000);
    }

    #[tokio::test]
    async fn get_run_shells_rupu_run_show_not_the_mirror() {
        struct StubExec {
            json: String,
            last_cmd: std::sync::Mutex<String>,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                *self.last_cmd.lock().unwrap() = remote.to_string();
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
        }

        let json = r#"{"kind":"run_show","version":1,"item":{"id":"run_a","status":"completed"}}"#;
        let stub = std::sync::Arc::new(StubExec {
            json: json.into(),
            last_cmd: std::sync::Mutex::new(String::new()),
        });
        // Mirror is EMPTY — before the fix this returned NotFound, because
        // get_run read the mirror (populated only by `spawn_tail_pump`, which
        // never saw this run).
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        let item = conn.get_run("run_a").await.unwrap();

        assert_eq!(
            item["id"], "run_a",
            "must return the CLI's `item` payload, not the empty mirror"
        );
        assert_eq!(item["status"], "completed");

        let cmd = stub.last_cmd.lock().unwrap().clone();
        assert!(
            cmd.contains("run") && cmd.contains("show") && cmd.contains("json"),
            "must shell `rupu run show --format json`: {cmd}"
        );
    }

    #[tokio::test]
    async fn get_run_maps_old_host_failure_to_unsupported_not_not_found() {
        struct FailExec;
        #[async_trait::async_trait]
        impl RemoteExec for FailExec {
            async fn run(&self, _remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                // An old remote rupu has no `run show`; `classify` treats it as
                // "launch an agent named show", which fails to load and exits
                // nonzero.
                Ok(RemoteOutput {
                    stdout: String::new(),
                    stderr: "error: agent 'show' not found".into(),
                    success: false,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
        }
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(FailExec));

        let err = conn.get_run("run_a").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unsupported(_)),
            "an old-host failure must map to Unsupported, never NotFound — NotFound \
             would be indistinguishable from \"this run does not exist\": {err:?}"
        );
    }

    #[tokio::test]
    async fn get_run_maps_a_remote_not_found_to_not_found() {
        // The remote explicitly said the run is absent — believe it. Reporting
        // Unsupported here would claim the HOST is broken when it answered
        // correctly.
        struct StubExec;
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, _remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                Ok(RemoteOutput {
                    stdout: String::new(),
                    stderr: "[error] run run_x: run `run_x` not found".into(),
                    success: false,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
        }
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(StubExec));

        let err = conn.get_run("run_x").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::NotFound(_)),
            "the remote explicitly reported the run as not found — this must \
             surface as NotFound, not Unsupported: {err:?}"
        );
    }

    #[tokio::test]
    async fn get_run_maps_an_old_host_to_unsupported_not_not_found() {
        // An old rupu lacking `run show` must NOT look like "the run does not
        // exist" — that would silently hide a run that is really there.
        struct StubExec;
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, _remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                Ok(RemoteOutput {
                    stdout: String::new(),
                    stderr: "run does not support `--format json` (supported: `table`)".into(),
                    success: false,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!("not used by get_run")
            }
        }
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(StubExec));

        let err = conn.get_run("run_x").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unsupported(_)),
            "an old host's format-gate rejection must map to Unsupported, not \
             NotFound — NotFound here would hide a run that really exists: {err:?}"
        );
    }

    #[tokio::test]
    async fn list_runs_preserves_rfc3339_for_merge_sort() {
        // rupu-cp's fan_out merge does a LEXICOGRAPHIC string compare on
        // started_at. A space-separated timestamp (' ' = 0x20 < 'T' = 0x54)
        // would sort every remote row after every local row at the same
        // instant. Guard the format.
        struct StubExec {
            json: String,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, _remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                Ok(RemoteOutput {
                    stdout: self.json.clone(),
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!()
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!()
            }
        }
        let json = r#"{"kind":"run_list","version":1,"rows":[
            {"id":"run_a","workflow_name":"w","status":"completed",
             "started_at":"2026-07-16T14:02:11Z","finished_at":null,"trigger":"manual",
             "usage":{"input_tokens":0,"output_tokens":0,"cached_tokens":0,
                      "total_tokens":0,"cost_usd":null,"priced":false,"runs":1},
             "turns":0,"duration_ms":null}
        ],"summary":{"count":1,"limit":1,"status_filter":null}}"#;
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(StubExec { json: json.into() }));
        let rows = conn
            .list_runs(RunListQuery {
                kind: RunKind::All,
                offset: 0,
                limit: 100,
                lifecycle: None,
            })
            .await
            .unwrap();
        let started = rows[0]["started_at"].as_str().unwrap();
        assert!(
            started.contains('T'),
            "started_at must stay RFC-3339: {started}"
        );
    }

    #[tokio::test]
    async fn ssh_dashboard_summary_sets_captured_at_and_tallies_active() {
        struct StubExec {
            runs_json: String,
            cycles_json: String,
            cmds: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                self.cmds.lock().unwrap().push(remote.to_string());
                let stdout = if remote.contains("autoflow") {
                    self.cycles_json.clone()
                } else {
                    self.runs_json.clone()
                };
                Ok(RemoteOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!()
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!()
            }
        }

        // `run_id` here would silently zero out every row: `rupu run list`
        // emits `RunListRow` verbatim, whose id field is `id`, not `run_id`.
        // r2 (awaiting_approval) is deliberately the OLDER of the two rows —
        // this is the real-data regression: an older awaiting-approval run
        // must never win `active_longest` over a younger running run, since
        // this field pairs with `active.running` on the "Active now" tile.
        let runs_json = r#"{"kind":"run_list","version":1,"rows":[
            {"id":"r1","workflow_name":"w","status":"running",
             "started_at":"__R1_STARTED__","finished_at":null,"trigger":"manual",
             "usage":{"input_tokens":0,"output_tokens":0,"cached_tokens":0,
                      "total_tokens":0,"cost_usd":null,"priced":false,"runs":1},
             "turns":0,"duration_ms":null},
            {"id":"r2","workflow_name":"w","status":"awaiting_approval",
             "started_at":"__R2_STARTED__","finished_at":null,"trigger":"cron",
             "usage":{"input_tokens":0,"output_tokens":0,"cached_tokens":0,
                      "total_tokens":0,"cost_usd":null,"priced":false,"runs":1},
             "turns":0,"duration_ms":null}
        ],"summary":{"count":2,"limit":10000,"status_filter":null}}"#;
        // Anchored to `now`: the query below asks for `Days30`, so hard-coded
        // fixture dates silently age out of the window and the test starts
        // failing on a calendar date rather than on a code change. `r1` is the
        // older of the two so it stays the `active_longest` pick.
        let r1_started = chrono::Utc::now() - chrono::Duration::hours(2);
        let r2_started = chrono::Utc::now() - chrono::Duration::hours(1);
        let runs_json = runs_json
            .replace(
                "__R1_STARTED__",
                &r1_started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            )
            .replace(
                "__R2_STARTED__",
                &r2_started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            );
        let cycles_json = r#"{"kind":"autoflow_history","version":1,"rows":[]}"#;

        let stub = std::sync::Arc::new(StubExec {
            runs_json,
            cycles_json: cycles_json.into(),
            cmds: std::sync::Mutex::new(Vec::new()),
        });
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&stub));

        let before = chrono::Utc::now();
        let s = conn
            .dashboard_summary(crate::host::dashboard_summary::DashboardRange::Days30)
            .await
            .unwrap();

        assert_eq!(s.active.running, 1);
        assert_eq!(s.active.awaiting_approval, 1);
        let al = s
            .active_longest
            .expect("one running run in hand — expected an active_longest");
        assert_eq!(
            al.run_id, "r1",
            "r1 is the only RUNNING row; r2 (awaiting_approval) is older but must \
             never win active_longest — that field pairs with active.running"
        );
        let total_manual: u64 = s.throughput_buckets.iter().map(|b| b.manual).sum();
        let total_cron: u64 = s.throughput_buckets.iter().map(|b| b.cron).sum();
        assert_eq!(total_manual, 1, "r1 is manual-triggered");
        assert_eq!(total_cron, 1, "r2 is cron-triggered");
        assert_eq!(
            s.cycles.clean, None,
            "SSH cannot report the clean/with-failures breakdown — must stay None, never a fabricated 0"
        );
        assert_eq!(s.cycles.with_failures, None);
        assert!(
            s.captured_at >= before,
            "captured_at must be stamped when the host was actually read"
        );
        assert_eq!(
            s.findings_open, None,
            "SSH has no findings surface — this must be None, never a fabricated Some(0)"
        );
    }

    #[tokio::test]
    async fn ssh_dashboard_summary_truncates_terminal_bucket_ts_to_midnight() {
        // Regression test for the SSH-bucket-drop bug (C1): the connector used
        // to key its bucket map by day-string but stamp `ts` with the RAW
        // `started_at` of the first terminal run seen that day. `ts` then
        // never equalled a midnight fill-grid cursor
        // (`summary_build::fill_bucket_grid`), so this host's terminal counts
        // were silently dropped after merging with any other host's
        // (`api::dashboard::merge_dashboard_summaries`).
        struct StubExec {
            runs_json: String,
        }
        #[async_trait::async_trait]
        impl RemoteExec for StubExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                let stdout = if remote.contains("autoflow") {
                    r#"{"kind":"autoflow_history","version":1,"rows":[]}"#.to_string()
                } else {
                    self.runs_json.clone()
                };
                Ok(RemoteOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!()
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!()
            }
        }

        // A completed run at a raw, decidedly non-midnight timestamp.
        //
        // Anchored to `now` rather than a frozen date: the query below asks for
        // `Days30`, so a hard-coded fixture silently ages out of the window and
        // the test starts failing on a calendar date rather than on a code
        // change. Two days back is safely inside the window while still being a
        // different day from "today" in every timezone.
        let started = (chrono::Utc::now() - chrono::Duration::days(2))
            .date_naive()
            .and_hms_opt(13, 47, 22)
            .expect("13:47:22 is a valid time")
            .and_utc();
        let finished = started + chrono::Duration::minutes(3);
        let runs_json = format!(
            r#"{{"kind":"run_list","version":1,"rows":[
            {{"id":"r1","workflow_name":"w","status":"completed",
             "started_at":"{}","finished_at":"{}","trigger":"manual",
             "usage":{{"input_tokens":0,"output_tokens":0,"cached_tokens":0,
                      "total_tokens":0,"cost_usd":null,"priced":false,"runs":1}},
             "turns":0,"duration_ms":null}}
        ],"summary":{{"count":1,"limit":10000,"status_filter":null}}}}"#,
            started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            finished.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(StubExec { runs_json }));

        let s = conn
            .dashboard_summary(crate::host::dashboard_summary::DashboardRange::Days30)
            .await
            .unwrap();

        assert_eq!(
            s.terminal_buckets.len(),
            1,
            "expected exactly one terminal bucket, got {:?}",
            s.terminal_buckets
        );
        let expected_midnight = started
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("midnight is a valid time")
            .and_utc();
        assert_eq!(
            s.terminal_buckets[0].ts, expected_midnight,
            "bucket ts must be midnight-truncated, not the raw started_at \
             ({started}) — a non-midnight ts never matches a \
             fill-grid cursor and is silently dropped"
        );
        assert_eq!(s.terminal_buckets[0].completed, 1);

        // The throughput bucket for the same run must be midnight-truncated
        // too — the same C1-class bug (a non-midnight ts silently dropped at
        // merge) applies equally to `throughput_buckets`.
        assert_eq!(s.throughput_buckets.len(), 1);
        assert_eq!(s.throughput_buckets[0].ts, expected_midnight);
        assert_eq!(s.throughput_buckets[0].manual, 1);
    }

    #[test]
    fn transcript_row_maps_to_agent_run_shape() {
        let row = serde_json::json!({
            "run_id": "run_1", "scope": "active", "title": null,
            "agent": "oracle-enumerator-glm", "status": "rejected",
            "total_tokens": 42, "started_at": "2026-07-02 00:15:04"
        });
        let m = transcript_row_to_agent_run(&row);
        assert_eq!(m["run_id"], "run_1");
        assert_eq!(m["source"], "standalone");
        assert_eq!(m["agent"], "oracle-enumerator-glm");
        assert_eq!(m["status"], "rejected");
        assert_eq!(m["usage"]["total_tokens"], 42);
        assert_eq!(m["turns"], 0);
        assert!(m["session_id"].is_null());
        assert!(m["duration_ms"].is_null());
        // An older remote's row has no customer: the mapped row has none
        // either, so a customer filter reads the host as unable to say.
        assert!(!m.as_object().unwrap().contains_key("customer"));
        assert!(!m.as_object().unwrap().contains_key("customer_derived"));
    }

    /// A newer remote's row carries its customer through (`null` included).
    #[test]
    fn transcript_row_keeps_the_customer_keys_it_has() {
        let base = serde_json::json!({
            "run_id": "run_1", "agent": "a", "status": "completed",
            "total_tokens": 1, "started_at": "2026-07-02 00:15:04",
        });
        let mut acme = base.clone();
        acme["customer"] = serde_json::json!("acme");
        acme["customer_derived"] = serde_json::json!(true);
        let m = transcript_row_to_agent_run(&acme);
        assert_eq!(m["customer"], "acme");
        assert_eq!(m["customer_derived"], true);

        let mut none = base;
        none["customer"] = serde_json::Value::Null;
        none["customer_derived"] = serde_json::json!(false);
        let m = transcript_row_to_agent_run(&none);
        assert!(m.as_object().unwrap().contains_key("customer"));
        assert!(m["customer"].is_null());
    }

    #[test]
    fn history_row_maps_to_autoflow_event_shape() {
        let row = serde_json::json!({
            "at": "2026-05-14T22:58:15Z", "cycle_id": "afc_1", "mode": "serve",
            "worker": "matt@host", "event": "wake_consumed",
            "issue": "github:o/r/issues/20", "source": "-", "workflow": "-",
            "repo": "github:o/r", "run": "-", "wake": "wake_9", "detail": "cronpoll"
        });
        let m = history_row_to_autoflow_event(&row);
        assert_eq!(m["event_id"], "wake_9");
        assert_eq!(m["cycle_id"], "afc_1");
        assert_eq!(m["kind"], "wake_consumed");
        assert_eq!(m["issue_display_ref"], "github:o/r/issues/20");
        assert!(m["workflow"].is_null(), "dash → null");
        assert!(m["run_id"].is_null(), "dash → null");
        assert_eq!(m["worker_name"], "matt@host");

        // No wake → synthesized stable event_id from cycle_id:at.
        let row2 = serde_json::json!({
            "at": "2026-05-14T22:58:15Z", "cycle_id": "afc_2", "event": "cycle_started", "wake": "-"
        });
        assert_eq!(
            history_row_to_autoflow_event(&row2)["event_id"],
            "afc_2:2026-05-14T22:58:15Z"
        );
    }

    #[test]
    fn history_rows_aggregate_into_cycles() {
        let rows = vec![
            serde_json::json!({"at":"2026-05-14T10:00:00Z","cycle_id":"afc_1","mode":"serve","worker":"w","event":"cycle_started","workflow":"wf-a","run":"run_1"}),
            serde_json::json!({"at":"2026-05-14T10:05:00Z","cycle_id":"afc_1","mode":"serve","worker":"w","event":"run_finished","workflow":"wf-b","run":"run_2"}),
            serde_json::json!({"at":"2026-05-14T09:00:00Z","cycle_id":"afc_2","mode":"serve","worker":"w","event":"cycle_started","workflow":"-","run":"-"}),
        ];
        let cycles = history_rows_to_autoflow_cycles(&rows);
        assert_eq!(cycles.len(), 2);
        let c1 = cycles.iter().find(|c| c["cycle_id"] == "afc_1").unwrap();
        assert_eq!(c1["started_at"], "2026-05-14T10:00:00Z");
        assert_eq!(c1["finished_at"], "2026-05-14T10:05:00Z");
        assert_eq!(c1["workflow_count"], 2);
        assert_eq!(c1["run_ids"].as_array().unwrap().len(), 2);
        let c2 = cycles.iter().find(|c| c["cycle_id"] == "afc_2").unwrap();
        assert_eq!(c2["workflow_count"], 0);
        assert_eq!(c2["run_ids"].as_array().unwrap().len(), 0);
        assert_eq!(c2["ran_cycles"], 0);
    }

    #[tokio::test]
    async fn info_reports_remote_rupu_version() {
        struct VerExec;
        #[async_trait::async_trait]
        impl RemoteExec for VerExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                let stdout = if remote.contains("--version") {
                    "rupu 0.35.2\n".to_string()
                } else {
                    String::new()
                };
                Ok(RemoteOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!()
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!()
            }
        }
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(VerExec));
        let info = conn.info().await.unwrap();
        assert!(info.reachable);
        assert_eq!(info.version.as_deref(), Some("0.35.2"));
    }

    /// A beta build prints a trailing `(beta)` marker after the version
    /// (`rupu 0.77.0-beta.13 (beta)`) — the trailing-token approach would
    /// grab `"(beta)"` itself; `info` must instead take the first token that
    /// starts with a digit, so the reported version is the semver token.
    #[tokio::test]
    async fn info_reports_remote_rupu_version_on_beta_build() {
        struct BetaVerExec;
        #[async_trait::async_trait]
        impl RemoteExec for BetaVerExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                let stdout = if remote.contains("--version") {
                    "rupu 0.77.0-beta.13 (beta)\n".to_string()
                } else {
                    String::new()
                };
                Ok(RemoteOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!()
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!()
            }
        }
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(BetaVerExec));
        let info = conn.info().await.unwrap();
        assert!(info.reachable);
        assert_eq!(info.version.as_deref(), Some("0.77.0-beta.13"));
    }

    #[tokio::test]
    async fn info_reachable_but_version_none_when_rupu_missing() {
        // `true` succeeds (ssh works) but `rupu --version` exits nonzero.
        struct NoRupuExec;
        #[async_trait::async_trait]
        impl RemoteExec for NoRupuExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                let success = !remote.contains("--version");
                Ok(RemoteOutput {
                    stdout: String::new(),
                    stderr: if success {
                        String::new()
                    } else {
                        "rupu: command not found".into()
                    },
                    success,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!()
            }
            async fn run_bytes(
                &self,
                _c: &str,
                _s: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                unimplemented!()
            }
        }
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(NoRupuExec));
        let info = conn.info().await.unwrap();
        assert!(info.reachable, "ssh works even if rupu is missing");
        assert!(info.version.is_none());
    }

    #[tokio::test]
    async fn launch_run_mints_creates_mirror_and_dispatches() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let run_id = conn
            .launch_run(crate::launcher::LaunchRequest {
                engagement_profiles: Vec::new(),
                file: None,
                workflow: "deploy".into(),
                inputs: Default::default(),
                mode: Some("bypass".into()),
                target: None,
                working_dir: None,
            })
            .await
            .unwrap();

        assert!(run_id.starts_with("run_"), "run_id must start with run_");

        // Mirror run exists, attributed to host_abc.
        let rec = run_store.load(&run_id).unwrap();
        assert_eq!(rec.worker_id.as_deref(), Some("host_abc"));

        // Dispatched a detached remote `rupu workflow run … --run-id <id> --plain`.
        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'run'")
                && c.contains(&format!("'{run_id}'"))
                && c.contains("'--plain'")),
            "dispatch command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| c.contains("setsid") || c.contains("nohup")),
            "command must be wrapped for detachment: {cmds:?}"
        );
    }

    /// Seed a mirrored run owned by `host_abc` whose step_results claim
    /// `remote` — the shape every allowlist test starts from.
    async fn seed_claimed_run(
        conn: &SshHostConnector,
        run_store: &rupu_orchestrator::RunStore,
        run_id: &str,
        remote: &str,
        terminal: bool,
    ) {
        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Workflow,
            name: "wf".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();
        run_store
            .append_step_result(
                run_id,
                &rupu_orchestrator::runs::StepResultRecord {
                    step_id: "build".into(),
                    run_id: "run_01STEPX".into(),
                    transcript_path: std::path::PathBuf::from(remote),
                    output: String::new(),
                    success: true,
                    skipped: false,
                    rendered_prompt: String::new(),
                    kind: Default::default(),
                    items: vec![],
                    findings: vec![],
                    iterations: 0,
                    resolved: true,
                    finished_at: chrono::Utc::now(),
                    loop_iteration: None,
                    run_outcome: None,
                    host: None,
                    codename: None,
                    cause: None,
                    error: None,
                    started_at: None,
                },
            )
            .unwrap();
        if terminal {
            conn.mirror
                .finish(run_id, &conn.host_id, "completed")
                .await
                .unwrap();
        }
    }

    #[test]
    fn ssh_local_transcript_path_maps_into_the_host_cache() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let recorded = std::path::Path::new("/home/ci/proj/.rupu/transcripts/run_01STEP.jsonl");
        assert_eq!(
            conn.local_transcript_path(recorded),
            tmp.path()
                .join("mirror/host_abc/transcripts/run_01STEP.jsonl")
        );
        // A non-transcript path maps to itself, so the handler's "is it a
        // local file" check fails and the request falls to the run-scoped
        // branch, which rejects it.
        let odd = std::path::Path::new("/etc/passwd");
        assert_eq!(conn.local_transcript_path(odd), odd.to_path_buf());
    }

    #[tokio::test]
    async fn ssh_pull_transcript_requires_the_run_to_claim_the_path() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01STEP.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01OWNED", claimed, false).await;

        let other = std::path::Path::new("/home/ci/proj/.rupu/transcripts/run_01OTHER.jsonl");
        let err = conn
            .pull_transcript("run_01OWNED", other, false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Invalid(ref m) if m.contains("did not record")),
            "{err}"
        );

        let err = conn
            .pull_transcript("run_01MISSING", std::path::Path::new(claimed), false)
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::NotFound(_)), "{err}");

        // Nothing was shelled for a refused pull.
        assert!(fake
            .commands
            .lock()
            .unwrap()
            .iter()
            .all(|c| !c.starts_with("cat ")));
    }

    #[tokio::test]
    async fn ssh_pull_transcript_rejects_a_run_owned_by_another_host() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01STEP.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01FOREIGN", claimed, false).await;
        let mut rec = run_store.load("run_01FOREIGN").unwrap();
        rec.worker_id = Some("host_other".into());
        run_store.update(&rec).unwrap();

        let err = conn
            .pull_transcript("run_01FOREIGN", std::path::Path::new(claimed), false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Invalid(ref m) if m.contains("does not belong")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn ssh_pull_transcript_writes_cache_and_marks_complete_only_when_terminal() {
        let mut fake = FakeExec::ok(vec![]);
        fake.cat_transcript_stdout =
            Some("{\"type\":\"run_start\"}\n{\"type\":\"turn_start\"}\n".into());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01STEP.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01PULL", claimed, false).await;
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01STEP.jsonl");

        conn.pull_transcript("run_01PULL", std::path::Path::new(claimed), false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\"type\":\"run_start\"}\n{\"type\":\"turn_start\"}\n"
        );
        assert!(
            !crate::host::transcript_paths::is_complete(&cache),
            "non-terminal pull is a snapshot"
        );

        conn.pull_transcript("run_01PULL", std::path::Path::new(claimed), true)
            .await
            .unwrap();
        assert!(crate::host::transcript_paths::is_complete(&cache));
        // Two sequential pulls, two distinct (ULID-named) tmp files, both
        // renamed away — a fixed `{cache}.tmp` would be shared by concurrent
        // pulls and could splice two bodies into one renamed-in file.
        let strays: Vec<_> = std::fs::read_dir(cache.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(strays.is_empty(), "stray tmp files left behind: {strays:?}");

        let cmds = fake.commands.lock().unwrap();
        let cat = cmds
            .iter()
            .find(|c| c.starts_with("cat "))
            .expect("a cat was issued");
        assert!(
            cat.contains(&format!("'{claimed}'")),
            "path must be single-quoted: {cat}"
        );
        assert!(
            cat.contains("__RUPU_NO_FILE__"),
            "absent-file sentinel present: {cat}"
        );
    }

    #[tokio::test]
    async fn ssh_pull_transcript_absent_remote_file_is_an_empty_complete_answer() {
        let mut fake = FakeExec::ok(vec![]);
        fake.cat_transcript_stdout = Some("__RUPU_NO_FILE__\n".into());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01NONE.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01ABSENT", claimed, false).await;
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01NONE.jsonl");

        conn.pull_transcript("run_01ABSENT", std::path::Path::new(claimed), true)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&cache).unwrap(), "");
        assert!(crate::host::transcript_paths::is_complete(&cache));
    }

    #[tokio::test]
    async fn ssh_pull_transcript_offline_is_unreachable_and_leaves_no_cache() {
        let fake = std::sync::Arc::new(FakeExec::offline(
            "ssh: connect to host mini port 22: No route",
        ));
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01OFF.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01OFFLINE", claimed, false).await;

        let err = conn
            .pull_transcript("run_01OFFLINE", std::path::Path::new(claimed), true)
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Unreachable(_)), "{err}");
        assert!(!tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01OFF.jsonl")
            .exists());
    }

    /// Poll a cache file until `needle` shows up (or give up after ~1s).
    async fn wait_for_cache(cache: &std::path::Path, needle: &str) {
        for _ in 0..100 {
            if std::fs::read_to_string(cache)
                .map(|s| s.contains(needle))
                .unwrap_or(false)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{needle:?} never appeared in {}", cache.display());
    }

    #[tokio::test]
    async fn ssh_ensure_transcript_feed_tails_the_claimed_path_into_the_cache() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![r#"{"type":"run_start"}"#.into()]));
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01FEED.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01FEEDRUN", claimed, false).await;
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01FEED.jsonl");

        let guard = conn
            .ensure_transcript_feed("run_01FEEDRUN", std::path::Path::new(claimed))
            .await
            .unwrap();
        wait_for_cache(&cache, "run_start").await;
        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\"type\":\"run_start\"}\n"
        );
        {
            let cmds = fake.commands.lock().unwrap();
            assert!(
                cmds.iter()
                    .any(|c| c == &format!("tail -n +1 -F '{claimed}'")),
                "{cmds:?}"
            );
        }
        drop(guard);

        let err = match conn
            .ensure_transcript_feed(
                "run_01FEEDRUN",
                std::path::Path::new("/home/ci/proj/.rupu/transcripts/run_01X.jsonl"),
            )
            .await
        {
            Ok(_) => panic!("expected an Invalid error for an unclaimed path"),
            Err(e) => e,
        };
        assert!(matches!(err, HostConnectorError::Invalid(_)));
    }

    /// C1: the web transcript panel mounts a GET and an SSE stream for the
    /// same path. The stream's feed holds an append handle on the cache's
    /// inode; the GET's `pull_transcript` used to `rename` a freshly written
    /// file over that dentry, stranding the feed on an unlinked inode — the
    /// stream went permanently quiet and, because `alive()` stayed true, every
    /// later subscriber joined the same zombie. A pull now steps aside.
    #[tokio::test]
    async fn ssh_pull_transcript_steps_aside_for_a_live_feed() {
        let mut fake = FakeExec::ok(vec![r#"{"type":"run_start"}"#.into()]);
        fake.cat_transcript_stdout = Some("THIS MUST NEVER REACH THE CACHE\n".into());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01LIVE.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01LIVERUN", claimed, false).await;
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01LIVE.jsonl");

        let _guard = conn
            .ensure_transcript_feed("run_01LIVERUN", std::path::Path::new(claimed))
            .await
            .unwrap();
        wait_for_cache(&cache, "run_start").await;
        let before = std::fs::read_to_string(&cache).unwrap();
        let cats_before = fake
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("cat "))
            .count();

        // Ok(()) — the handler then serves the file the feed is filling.
        conn.pull_transcript("run_01LIVERUN", std::path::Path::new(claimed), false)
            .await
            .unwrap();

        let cats_after = fake
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("cat "))
            .count();
        assert_eq!(cats_before, cats_after, "no new `cat` was shelled");
        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            before,
            "the feed's cache was left untouched"
        );
        assert!(
            !crate::host::transcript_paths::is_complete(&cache),
            "stepping aside never marks the cache authoritative"
        );
    }

    /// C1, other half: the TERMINAL pull is authoritative and must still win
    /// over a live feed — by RETIRING it first and then doing the ordinary
    /// atomic tmp+rename, so the pull is the file's only writer.
    ///
    /// Sharing the file with the feed (either writer going second) is what
    /// makes a wrong `.complete` body possible, and a `.complete` body is
    /// never repaired: the read path serves it verbatim and `subscribe`
    /// refuses to tail it.
    #[tokio::test]
    async fn terminal_pull_retires_the_live_feed_then_writes_atomically() {
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01RETIRE.jsonl";
        // The feed's replay and the authoritative body deliberately differ:
        // if the retired feed ever appended again, or truncated on top, the
        // exact-bytes assertion below would catch it.
        let mut fake = FakeExec::ok(vec![r#"{"type":"run_start"}"#.into()]);
        fake.batch_cat_stdout = Some(format!(
            "==> {claimed} <==\n{{\"type\":\"run_start\"}}\n{{\"type\":\"run_complete\"}}\n\n==> end <==\n"
        ));
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        seed_claimed_run(&conn, &run_store, "run_01RETIRERUN", claimed, false).await;
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01RETIRE.jsonl");

        let _guard = conn
            .ensure_transcript_feed("run_01RETIRERUN", std::path::Path::new(claimed))
            .await
            .unwrap();
        wait_for_cache(&cache, "run_start").await;
        // The registry hands out ONE handle per file, so subscribing again
        // returns the very handle the guard holds — the way to observe its
        // liveness (a `FeedGuard` is opaque).
        let handle = conn
            .lazy
            .subscribe(claimed, &cache)
            .await
            .unwrap()
            .expect("a live feed is shared, not refused");
        assert!(handle.alive());
        assert!(conn.lazy.has_live_feed(&cache).await);

        pump_pull_step_transcripts(
            fake.as_ref(),
            &conn.mirror,
            &conn.lazy,
            "run_01RETIRERUN",
            "host_abc",
        )
        .await;

        assert!(
            !handle.alive(),
            "the feed must be stopped before the authoritative write"
        );
        assert!(!conn.lazy.has_live_feed(&cache).await);
        assert_eq!(
            conn.lazy.live_feeds().await,
            0,
            "the registry entry is gone, so the ssh child is released"
        );
        assert!(
            crate::host::transcript_paths::is_complete(&cache),
            "the pull's result is authoritative"
        );
        // Settle, then assert the bytes are EXACTLY the batched body: a
        // retired feed never appends again, and never truncates on top.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\"type\":\"run_start\"}\n{\"type\":\"run_complete\"}\n"
        );
        // Atomic write ⇒ no tmp survives.
        let strays: Vec<_> = std::fs::read_dir(cache.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(strays.is_empty(), "stray tmp files left behind: {strays:?}");
    }

    /// The terminal pull's run-store scan (`recorded_transcript_paths`)
    /// runs on the blocking pool: parked on a FIFO `events.jsonl`, the
    /// runtime keeps ticking.
    #[tokio::test(flavor = "current_thread")]
    async fn terminal_pull_scans_the_run_store_off_the_runtime() {
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01SCAN.jsonl";
        let mut fake = FakeExec::ok(vec![]);
        fake.batch_cat_stdout = Some(format!(
            "==> {claimed} <==\n{{\"type\":\"run_start\"}}\n\n==> end <==\n"
        ));
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        seed_claimed_run(&conn, &run_store, "run_01SCANRUN", claimed, false).await;
        let events = run_store.events_path("run_01SCANRUN");
        if !make_fifo(&events) {
            eprintln!("mkfifo unavailable; skipping");
            return;
        }
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01SCAN.jsonl");

        let pull = pump_pull_step_transcripts(
            fake.as_ref(),
            &conn.mirror,
            &conn.lazy,
            "run_01SCANRUN",
            "host_abc",
        );
        assert_runtime_live_while_parked_on(pull, &events, false).await;

        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\"type\":\"run_start\"}\n"
        );
        assert!(crate::host::transcript_paths::is_complete(&cache));
    }

    /// The terminal pull's cache write (tmp + rename + `.complete`) runs on
    /// the blocking pool: parked on a FIFO `.complete` mark, the runtime
    /// keeps ticking — and the rename has already landed when the mark
    /// write starts.
    #[tokio::test(flavor = "current_thread")]
    async fn terminal_pull_writes_the_cache_off_the_runtime() {
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01WRITE.jsonl";
        let mut fake = FakeExec::ok(vec![]);
        fake.batch_cat_stdout = Some(format!(
            "==> {claimed} <==\n{{\"type\":\"run_complete\"}}\n\n==> end <==\n"
        ));
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        seed_claimed_run(&conn, &run_store, "run_01WRITERUN", claimed, false).await;
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01WRITE.jsonl");
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        // Not a regular file, so `is_complete` still says "pull this one".
        let mark = crate::host::transcript_paths::complete_marker(&cache);
        if !make_fifo(&mark) {
            eprintln!("mkfifo unavailable; skipping");
            return;
        }

        let pull = pump_pull_step_transcripts(
            fake.as_ref(),
            &conn.mirror,
            &conn.lazy,
            "run_01WRITERUN",
            "host_abc",
        );
        assert_runtime_live_while_parked_on(pull, &mark, true).await;

        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\"type\":\"run_complete\"}\n"
        );
    }

    /// `pull_transcript`'s allowlist check (`authorize_remote_transcript`'s
    /// `RunStore::load` + `recorded_transcript_paths`) runs on the blocking
    /// pool.
    #[tokio::test(flavor = "current_thread")]
    async fn ssh_pull_transcript_authorizes_off_the_runtime() {
        let mut fake = FakeExec::ok(vec![]);
        fake.cat_transcript_stdout = Some("{\"type\":\"run_start\"}\n".into());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01AUTH.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01AUTHRUN", claimed, false).await;
        let events = run_store.events_path("run_01AUTHRUN");
        if !make_fifo(&events) {
            eprintln!("mkfifo unavailable; skipping");
            return;
        }
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01AUTH.jsonl");

        let pull = conn.pull_transcript("run_01AUTHRUN", std::path::Path::new(claimed), false);
        assert_runtime_live_while_parked_on(pull, &events, false)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\"type\":\"run_start\"}\n"
        );
    }

    /// `pull_transcript`'s cache write runs on the blocking pool.
    #[tokio::test(flavor = "current_thread")]
    async fn ssh_pull_transcript_writes_the_cache_off_the_runtime() {
        let mut fake = FakeExec::ok(vec![]);
        fake.cat_transcript_stdout = Some("{\"type\":\"run_complete\"}\n".into());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        let claimed = "/home/ci/proj/.rupu/transcripts/run_01PWRITE.jsonl";
        seed_claimed_run(&conn, &run_store, "run_01PWRITERUN", claimed, true).await;
        let cache = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01PWRITE.jsonl");
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let mark = crate::host::transcript_paths::complete_marker(&cache);
        if !make_fifo(&mark) {
            eprintln!("mkfifo unavailable; skipping");
            return;
        }

        let pull = conn.pull_transcript("run_01PWRITERUN", std::path::Path::new(claimed), true);
        assert_runtime_live_while_parked_on(pull, &mark, true)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\"type\":\"run_complete\"}\n"
        );
    }

    #[tokio::test]
    async fn cancel_approve_reject_issue_remote_commands() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        // run_id only needs to be a valid shell token for the assertion;
        // cancel/approve/reject never touch the local store.
        let run_id = "run_01TESTCONTROLOK";

        conn.cancel_run(run_id).await.unwrap();
        conn.approve_run(run_id, "bypass").await.unwrap();
        conn.reject_run(run_id, Some("nope")).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'cancel'")
                && c.contains(&format!("'{run_id}'"))),
            "cancel command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'approve'")
                && c.contains(&format!("'{run_id}'"))
                && c.contains("'--mode'")
                && c.contains("'bypass'")),
            "approve command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'reject'")
                && c.contains(&format!("'{run_id}'"))
                && c.contains("'--reason'")
                && c.contains("'nope'")),
            "reject command not found in: {cmds:?}"
        );
    }

    #[test]
    fn ssh_serves_runs_from_local_mirror() {
        // SSH runs are created in, and tailed into, the coordinator's own
        // RunStore by NodeMirror, so run-scoped detail endpoints must read
        // that mirror rather than attempt a generic GET this transport
        // structurally cannot serve (see `proxy_get_json`).
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(FakeExec::ok(vec![])));
        assert!(conn.serves_runs_from_local_mirror());
    }

    #[test]
    fn ssh_connects_per_request() {
        // Each command is a fresh ssh process: pollers (`wait`) slow down.
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(FakeExec::ok(vec![])));
        assert!(conn.connects_per_request());
    }

    #[tokio::test]
    async fn ssh_pause_run_invokes_remote() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let run_id = "run_01TESTPAUSEOK";

        conn.pause_run(run_id).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'pause'")
                && c.contains(&format!("'{run_id}'"))),
            "pause command not found in: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn ssh_pause_run_offline_surfaces_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline("connection refused"));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn.pause_run("run_01TESTPAUSEOFFLINE").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "expected Unreachable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn ssh_resume_run_dispatches_detached_remote_resume() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let run_id = "run_01TESTRESUMEOK";

        conn.resume_run(run_id).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'resume'")
                && c.contains(&format!("'{run_id}'"))
                && (c.contains("setsid") || c.contains("nohup"))),
            "detached resume command not found in: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn ssh_resume_run_offline_surfaces_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline("connection refused"));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn
            .resume_run("run_01TESTRESUMEOFFLINE")
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "expected Unreachable, got {err:?}"
        );
    }

    /// One ssh session per resume: the feature check and the dispatch are a
    /// single remote command, so the variant is chosen by the binary that
    /// then runs it, and a click costs no extra connection to the host.
    #[tokio::test]
    async fn ssh_resume_run_checks_features_and_dispatches_in_one_command() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let run_id = "run_01TESTRESUMEONECMD";

        conn.resume_run(run_id).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert_eq!(cmds.len(), 1, "{cmds:?}");
        assert!(cmds[0].contains("'__features'"), "{}", cmds[0]);
    }

    /// The resume command's contract, through a real shell, against a fake
    /// remote `rupu` that records the argv it is resumed with: only a
    /// remote whose `rupu __features` lists the feature is sent
    /// `--if-unfinished`. An older remote (clap rejects `__features`), one
    /// listing other features, one printing an unreadable report, and one
    /// with no `rupu` at all each get the bare command — and the shell
    /// says which it ran.
    #[test]
    fn resume_command_sends_if_unfinished_only_to_a_remote_advertising_it() {
        let report =
            serde_json::to_string(&crate::node::protocol::FeaturesReport::current()).unwrap();
        let run_id = "run_01E2ERESUMEFEATURES";
        let old_clap = "echo \"error: unrecognized subcommand '__features'\" >&2; exit 2";
        let cases: [(&str, Option<String>, Option<&str>); 5] = [
            (
                "current rupu",
                Some(format!("echo '{report}'; exit 0")),
                Some("workflow resume run_01E2ERESUMEFEATURES --if-unfinished"),
            ),
            (
                "rupu predating __features",
                Some(old_clap.to_string()),
                Some("workflow resume run_01E2ERESUMEFEATURES"),
            ),
            (
                "rupu listing other features",
                Some(r#"echo '{"features":["agent.findings_profile"]}'; exit 0"#.to_string()),
                Some("workflow resume run_01E2ERESUMEFEATURES"),
            ),
            (
                "unreadable report",
                Some("echo 'not json'; exit 0".to_string()),
                Some("workflow resume run_01E2ERESUMEFEATURES"),
            ),
            ("no rupu", None, None),
        ];
        for (why, features, expected_argv) in cases {
            let bin = tempfile::tempdir().unwrap();
            let log = bin.path().join("resumed.log");
            if let Some(features) = &features {
                use std::os::unix::fs::PermissionsExt;
                let rupu = bin.path().join("rupu");
                std::fs::write(
                    &rupu,
                    format!(
                        "#!/bin/sh\nif [ \"$1\" = __features ]; then {features}; fi\necho \"$*\" >> '{}'\n",
                        log.display()
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&rupu, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(resume_command(run_id))
                .env("PATH", format!("{}:/usr/bin:/bin", bin.path().display()))
                .output()
                .expect("the resume shell itself must run");
            assert!(out.status.success(), "{why}: {out:?}");
            let marker = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let guarded = expected_argv.is_some_and(|a| a.ends_with("--if-unfinished"));
            assert_eq!(
                marker,
                if guarded { RESUME_GUARDED } else { RESUME_BARE },
                "{why}"
            );
            let Some(expected_argv) = expected_argv else {
                continue;
            };
            // The resume is detached: wait for the fake to record it.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let got = std::fs::read_to_string(&log).unwrap_or_default();
                if got.ends_with('\n') {
                    assert_eq!(got, format!("{expected_argv}\n"), "{why}");
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{why}: the detached resume never ran (log: {got:?})"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    }

    #[tokio::test]
    async fn ssh_archive_restore_delete_run_issue_remote_commands() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let run_id = "run_01TESTARCHIVEOK";

        conn.archive_run(run_id).await.unwrap();
        conn.restore_run(run_id).await.unwrap();
        conn.delete_run(run_id).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'archive-run'")
                && c.contains(&format!("'{run_id}'"))),
            "archive-run command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'restore-run'")
                && c.contains(&format!("'{run_id}'"))),
            "restore-run command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'workflow'")
                && c.contains("'delete-run'")
                && c.contains(&format!("'{run_id}'"))
                && c.contains("'--force'")),
            "delete-run command not found in: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn ssh_archive_run_offline_surfaces_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline("connection refused"));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn
            .archive_run("run_01TESTARCHIVEOFFLINE")
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "expected Unreachable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn ssh_archive_restore_delete_session_issue_remote_commands() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let id = "ses_01TESTARCHIVEOK";

        conn.archive_session(id).await.unwrap();
        conn.restore_session(id).await.unwrap();
        conn.delete_session(id).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'session'")
                && c.contains("'archive'")
                && c.contains(&format!("'{id}'"))),
            "session archive command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'session'")
                && c.contains("'restore'")
                && c.contains(&format!("'{id}'"))),
            "session restore command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'session'")
                && c.contains("'delete'")
                && c.contains(&format!("'{id}'"))
                && c.contains("'--force'")),
            "session delete command not found in: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn ssh_archive_session_offline_surfaces_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline("connection refused"));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn
            .archive_session("ses_01TESTARCHIVEOFFLINE")
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "expected Unreachable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn ssh_archive_delete_transcript_issue_remote_commands() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let id = "run_01TESTTRANSCRIPTOK";

        conn.archive_transcript(id, false).await.unwrap();
        conn.delete_transcript(id, false).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'transcript'")
                && c.contains("'archive'")
                && c.contains(&format!("'{id}'"))),
            "transcript archive command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'transcript'")
                && c.contains("'delete'")
                && c.contains(&format!("'{id}'"))
                && c.contains("'--force'")),
            "transcript delete command not found in: {cmds:?}"
        );
    }

    // PID-reuse escape hatch: `ignore_liveness: true` must append
    // `--ignore-liveness` to BOTH the archive and delete remote commands.
    #[tokio::test]
    async fn ssh_archive_delete_transcript_ignore_liveness_appends_flag() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let id = "run_01TESTTRANSCRIPTIGNORE";

        conn.archive_transcript(id, true).await.unwrap();
        conn.delete_transcript(id, true).await.unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("'transcript'")
                && c.contains("'archive'")
                && c.contains(&format!("'{id}'"))
                && c.contains("'--ignore-liveness'")),
            "transcript archive --ignore-liveness command not found in: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("'transcript'")
                && c.contains("'delete'")
                && c.contains(&format!("'{id}'"))
                && c.contains("'--force'")
                && c.contains("'--ignore-liveness'")),
            "transcript delete --ignore-liveness command not found in: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn ssh_archive_transcript_offline_surfaces_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline("connection refused"));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn
            .archive_transcript("run_01TESTTRANSCRIPTOFFLINE", false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "expected Unreachable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn offline_host_run_failure_surfaces_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::offline("connection refused"));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        // info() reports unreachable but does not error.
        let info = conn.info().await.unwrap();
        assert!(
            !info.reachable,
            "offline host should report reachable: false"
        );

        // launch_run maps a failed ssh dispatch to Unreachable.
        let err = conn
            .launch_run(crate::launcher::LaunchRequest {
                engagement_profiles: Vec::new(),
                file: None,
                workflow: "deploy".into(),
                inputs: Default::default(),
                mode: None,
                target: None,
                working_dir: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "expected Unreachable, got {err:?}"
        );
    }

    /// Verifies the tail pump:
    ///  1. Routes lines after a `==> …/events.jsonl <==` marker to events.jsonl.
    ///  2. Terminates via the cat-poll interval (NOT stream-end): the stream
    ///     pends forever after the finite lines, just like real `tail -F`.
    ///  3. Calls `mirror.finish` with the terminal status from `cat run.json`.
    ///
    /// `FakeExec::spawn_lines` returns `iter(lines).chain(pending())` — the
    /// stream never ends on its own.  The pump must detect termination through
    /// the `tokio::time::interval` arm that polls `cat run.json`.  The first
    /// interval tick fires immediately, so the pump completes near-instantly.
    /// The bounded poll (50 ms checks, 2 s ceiling) absorbs scheduler jitter.
    #[tokio::test]
    async fn tail_pump_routes_events_and_finishes_run() {
        let event_json = r#"{"type":"step_started","step":"s1"}"#;
        // Expanded absolute path (as the remote `tail` would emit after $HOME
        // expansion) — still ends with `events.jsonl`, so routing matches.
        let usage_json = r#"{"id":"01J0000000000000000000USG1","step_id":"s1","input_tokens":10}"#;
        let tail_lines = vec![
            "==> /home/ci/.rupu/runs/run_01TESTPUMP01/events.jsonl <==".to_string(),
            event_json.to_string(),
            "==> /home/ci/.rupu/runs/run_01TESTPUMP01/usage.jsonl <==".to_string(),
            usage_json.to_string(),
        ];
        let run_json = r#"{"run_id":"run_01TESTPUMP01","status":"completed"}"#;

        let fake = std::sync::Arc::new(FakeExec::with_cat_stdout(tail_lines, run_json.to_string()));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let run_id = "run_01TESTPUMP01";
        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Workflow,
            name: "test-wf".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        // Bounded poll: wait up to 2 s for the spawned pump task to finish
        // and flip the run status to Completed.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.status == rupu_orchestrator::RunStatus::Completed {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for pump to finish; status={:?}",
                    rec.status
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // The event line must have been appended to the run's events.jsonl.
        let events_path = run_store.events_path(run_id);
        let contents = std::fs::read_to_string(&events_path).unwrap_or_default();
        assert!(
            contents.contains(event_json),
            "expected event line in events.jsonl, got: {contents:?}"
        );

        // The usage ledger is tailed too, and its line lands in the mirror's
        // `usage.jsonl` — not misfiled into events.jsonl.
        assert!(
            !contents.contains(usage_json),
            "usage line must not be misfiled into events.jsonl: {contents:?}"
        );
        let usage =
            std::fs::read_to_string(run_store.usage_ledger_path(run_id)).unwrap_or_default();
        assert_eq!(
            usage.lines().collect::<Vec<_>>(),
            vec![usage_json],
            "expected the usage line in the mirrored usage.jsonl"
        );
        let commands = fake.commands.lock().unwrap().clone();
        let tail = commands
            .iter()
            .find(|c| c.starts_with("tail "))
            .expect("tail command recorded");
        assert!(
            tail.contains("$HOME/.rupu/runs/run_01TESTPUMP01/usage.jsonl"),
            "tail must include the usage ledger path, got: {tail}"
        );
    }

    /// The pump tails the run's coverage stream and, at terminal, replaces the
    /// tailed copy with the host's file: the tail can still be behind when the
    /// run turns terminal, the host's file is complete by then.
    #[test]
    fn tail_pump_mirrors_the_coverage_stream_and_replaces_it_at_terminal() {
        let run_id = "run_01COVPUMP";
        let mut fake = FakeExec::with_cat_stdout(
            vec![
                format!("==> $HOME/.rupu/runs/{run_id}/coverage.jsonl <=="),
                r#"{"ledger":"begin","v":1,"run_id":"run_01COVPUMP"}"#.to_string(),
            ],
            r#"{"status":"completed","final_output":"done."}"#,
        );
        fake.cat_coverage_stdout = Some(
            "{\"ledger\":\"begin\",\"v\":1,\"run_id\":\"run_01COVPUMP\"}\n{\"late\":true}\n"
                .to_string(),
        );
        let fake = std::sync::Arc::new(fake);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            conn.launch_agent(crate::agent_launcher::AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                agent: "sec".into(),
                prompt: None,
                mode: None,
                target: None,
                working_dir: None,
                run_id: Some(run_id.into()),
                findings_profile: None,
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: Default::default(),
                codename: None,
            })
            .await
            .unwrap();
            conn.await_run_mirror(run_id).await;
            let read = conn.unit_coverage(run_id).await.unwrap();
            assert_eq!(
                String::from_utf8(read.bytes).unwrap(),
                "{\"ledger\":\"begin\",\"v\":1,\"run_id\":\"run_01COVPUMP\"}\n{\"late\":true}\n",
                "terminal catch-up must replace the tailed copy with the host's file"
            );
            assert!(
                read.complete,
                "the authoritative replace landed, so the read is complete"
            );
        });
        let cmds = fake.commands.lock().unwrap();
        assert!(cmds.iter().any(|c| c.starts_with("tail ")
            && c.contains(&format!("$HOME/.rupu/runs/{run_id}/coverage.jsonl"))));
        // The stream rides the usage ledger's terminal round trip: no ssh
        // invocation of its own, and it lands BEFORE the transcript catch-up,
        // whose `cat` of a large transcript can outlast `await_run_mirror`.
        assert!(
            !cmds
                .iter()
                .any(|c| c.starts_with("cat ") && c.contains("/coverage.jsonl")),
            "no separate coverage cat: {cmds:?}"
        );
        let pull = cmds
            .iter()
            .position(|c| c == &ledger_pull_command(run_id))
            .expect("the terminal ledger pull ran");
        let transcript = cmds
            .iter()
            .position(|c| c.starts_with("cat ") && c.contains("/transcripts/"))
            .expect("the transcript catch-up ran");
        assert!(pull < transcript, "{cmds:?}");
    }

    /// The pull arrives, but `cat` failed reading both files part-way (a
    /// host-side read error): the framed sections are truncated, so neither
    /// is used — the usage ledger is not replaced, and the coverage copy is
    /// not replaced or marked complete even though the run is terminal.
    #[test]
    fn a_ledger_section_whose_cat_failed_is_not_used() {
        let run_id = "run_01COVCATFAIL";
        let tailed = "{\"ledger\":\"begin\",\"v\":1,\"run_id\":\"run_01COVCATFAIL\"}\n";
        let mut fake =
            FakeExec::with_cat_stdout(vec![], r#"{"status":"completed","final_output":"done."}"#);
        fake.cat_coverage_stdout = Some(format!("{tailed}{{\"trunc"));
        fake.cat_usage_stdout = Some(format!("{USAGE_ROW_1}\n"));
        fake.ledger_cat_status = (1, 1, 1);
        let fake = std::sync::Arc::new(fake);
        let (conn, store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(
            conn.mirror
                .create_run(run_id, &conn.host_id, &workflow_spec()),
        )
        .unwrap();
        std::fs::write(rupu_coverage::stream_path(&store.root, run_id), tailed).unwrap();
        rt.block_on(
            conn.mirror
                .append(run_id, &conn.host_id, ArtifactFile::Usage, USAGE_ROW_LATE),
        )
        .unwrap();

        rt.block_on(async {
            conn.spawn_tail_pump(run_id.to_string());
            conn.await_run_mirror(run_id).await;
            let read = conn.unit_coverage(run_id).await.unwrap();
            assert_eq!(String::from_utf8(read.bytes).unwrap(), tailed);
            assert!(!read.complete, "a cat that failed mid-file is not complete");
        });
        assert_eq!(
            std::fs::read_to_string(store.usage_ledger_path(run_id)).unwrap(),
            format!("{USAGE_ROW_LATE}\n"),
            "a usage section whose cat failed must not replace the ledger"
        );
    }

    /// The terminal pull fails in the ssh transport (throttled or dropped
    /// connection): the mirror keeps what the tail delivered, and the read
    /// says it is NOT known complete, so the coordinator warns instead of
    /// silently merging a short copy.
    ///
    /// The "tailed copy" is seeded before the pump is spawned (as in
    /// `coverage_catch_up_never_truncates_the_tailed_copy_with_an_empty_cat`),
    /// so the result does not depend on when the pump's probe runs.
    #[test]
    fn a_failed_terminal_ledger_pull_leaves_the_coverage_read_partial() {
        let run_id = "run_01COVPULLFAIL";
        let tailed = "{\"ledger\":\"begin\",\"v\":1,\"run_id\":\"run_01COVPULLFAIL\"}\n";
        let mut fake =
            FakeExec::with_cat_stdout(vec![], r#"{"status":"completed","final_output":"done."}"#);
        fake.cat_coverage_stdout = Some(format!("{tailed}{{\"late\":true}}\n"));
        fake.ledger_pull_fails = true;
        let fake = std::sync::Arc::new(fake);
        let (conn, store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(
            conn.mirror
                .create_run(run_id, &conn.host_id, &workflow_spec()),
        )
        .unwrap();
        std::fs::write(rupu_coverage::stream_path(&store.root, run_id), tailed).unwrap();

        rt.block_on(async {
            conn.spawn_tail_pump(run_id.to_string());
            conn.await_run_mirror(run_id).await;
            let read = conn.unit_coverage(run_id).await.unwrap();
            assert_eq!(String::from_utf8(read.bytes).unwrap(), tailed);
            assert!(!read.complete, "a pull that never arrived is not complete");
        });
        assert!(fake
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == &ledger_pull_command(run_id)));
    }

    /// The tail stream ENDS (ssh dropped) while the host's record is not yet
    /// terminal: the fallback still refreshes the mirrored stream from the
    /// host, but the run may still be writing it, so the copy is a snapshot —
    /// never marked complete.
    /// A `FakeExec` whose tail stream is finite: it ends after its lines, so
    /// the pump takes its stream-end fallback instead of the terminal probe.
    struct EndingTailExec(std::sync::Arc<FakeExec>);

    #[async_trait::async_trait]
    impl RemoteExec for EndingTailExec {
        async fn run(&self, c: &str) -> Result<RemoteOutput, RemoteExecError> {
            self.0.run(c).await
        }
        fn spawn_lines(&self, c: &str) -> Result<LineStream, RemoteExecError> {
            self.0.commands.lock().unwrap().push(c.to_string());
            let lines: Vec<std::io::Result<String>> =
                self.0.tail_lines.iter().cloned().map(Ok).collect();
            Ok(Box::pin(futures_util::stream::iter(lines)))
        }
        async fn run_bytes(
            &self,
            c: &str,
            stdin: Option<Vec<u8>>,
        ) -> Result<Vec<u8>, RemoteExecError> {
            self.0.run_bytes(c, stdin).await
        }
    }

    #[tokio::test]
    async fn the_stream_end_fallback_never_marks_a_non_terminal_runs_coverage_complete() {
        let run_id = "run_01COVSNAPSHOT";
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"running"}}"#);
        let mut fake = FakeExec::with_cat_stdout(vec![], run_json);
        let snapshot = "{\"ledger\":\"begin\",\"v\":1,\"run_id\":\"run_01COVSNAPSHOT\"}\n";
        fake.cat_coverage_stdout = Some(snapshot.to_string());
        let exec = std::sync::Arc::new(EndingTailExec(std::sync::Arc::new(fake)));
        let (conn, run_store, _tmp) = make_conn(exec);
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();
        conn.spawn_tail_pump(run_id.to_string());
        wait_until_finished(&run_store, run_id).await;

        let read = conn.unit_coverage(run_id).await.unwrap();
        assert_eq!(String::from_utf8(read.bytes).unwrap(), snapshot);
        assert!(!read.complete, "a non-terminal run's copy is a snapshot");
    }

    /// Every line of a landed ledger file, parsed.
    fn landed_lines(path: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    const NETFLOW_BEGIN: &str = r#"{"kind":"begin","v":1,"run_id":"run_01NFPUMP"}"#;
    const NETFLOW_LINE_RUN: &str = r#"{"kind":"line","ledger":"run_01NFPUMP","line":{"type":"dropped","count":1,"ts":"2026-10-14T00:00:00Z"}}"#;
    const NETFLOW_LINE_SUB: &str = r#"{"kind":"line","ledger":"sub_01NFCHILD","line":{"type":"dropped","count":2,"ts":"2026-10-14T00:00:01Z"}}"#;

    /// The terminal ledger pull brings the host's netflow stream in the same
    /// ssh round trip, and the mirror lands it as the terminal `run.json`
    /// is mirrored (spec 2026-10-14 §N2/§N3): the record is complete, lists
    /// every ledger the stream carried, and each ledger — a sub-agent's too —
    /// is a file in the coordinator's global netflow directory.
    #[tokio::test]
    async fn terminal_pull_lands_the_netflow_stream_complete() {
        let run_id = "run_01NFPUMP";
        let mut fake =
            FakeExec::with_cat_stdout(vec![], r#"{"status":"completed","final_output":"done."}"#);
        fake.cat_netflow_stdout = Some(format!(
            "{NETFLOW_BEGIN}\n{NETFLOW_LINE_RUN}\n{NETFLOW_LINE_SUB}\n"
        ));
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.launch_agent(crate::agent_launcher::AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            agent: "sec".into(),
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            run_id: Some(run_id.into()),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            codename: None,
        })
        .await
        .unwrap();
        wait_until_finished(&run_store, run_id).await;

        let record = rupu_netflow::land::read_landing_record(&run_store.root, run_id)
            .expect("the terminal pull landed a record");
        assert_eq!(record.status, rupu_netflow::land::LandingStatus::Complete);
        assert_eq!(record.host, conn.host_id);
        assert_eq!(record.reason, None);
        assert_eq!(record.ledgers, vec!["run_01NFPUMP", "sub_01NFCHILD"]);
        let netflow_dir = rupu_netflow::global_netflow_dir(tmp.path());
        // The landing carries each ledger line as a `serde_json::value::RawValue`
        // and lands its bytes exactly; comparing parsed values keeps the
        // assertion about the content rather than the fixture's spacing.
        assert_eq!(
            landed_lines(&netflow_dir.join("sub_01NFCHILD.jsonl")),
            vec![serde_json::json!({"type":"dropped","count":2,"ts":"2026-10-14T00:00:01Z"})],
            "the sub-agent's ledger lands under its own id, as raw lines"
        );
        assert!(netflow_dir.join("run_01NFPUMP.jsonl").exists());
        assert_eq!(
            std::fs::read_to_string(conn.mirror.netflow_path(run_id)).unwrap(),
            format!("{NETFLOW_BEGIN}\n{NETFLOW_LINE_RUN}\n{NETFLOW_LINE_SUB}\n"),
            "the mirrored stream is the host's file"
        );
        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c == &ledger_pull_command(run_id)),
            "the netflow stream rides the terminal ledger pull: {cmds:?}"
        );
        // Spec §N2: SSH pulls the stream only at the end — nothing reads it
        // before then, so it is not in the `tail -F` list.
        assert!(
            !cmds
                .iter()
                .any(|c| c.starts_with("tail ") && c.contains("/netflow.jsonl")),
            "netflow.jsonl must not be tailed: {cmds:?}"
        );
        assert!(
            !cmds
                .iter()
                .any(|c| c.starts_with("cat ") && c.contains("/netflow.jsonl")),
            "no separate netflow cat: {cmds:?}"
        );
    }

    /// The host's `cat` of `netflow.jsonl` failed (an older rupu that writes
    /// no stream, so the file is absent): the section did not arrive, so no
    /// copy is written and the mirror records the run `unavailable` at
    /// terminal — never "the unit made no calls".
    #[tokio::test]
    async fn a_netflow_section_that_did_not_arrive_lands_unavailable() {
        let run_id = "run_01NFABSENT";
        let mut fake =
            FakeExec::with_cat_stdout(vec![], r#"{"status":"completed","final_output":"done."}"#);
        // The host has no file: `cat` exits 1 and prints nothing.
        fake.ledger_cat_status = (0, 0, 1);
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();
        conn.spawn_tail_pump(run_id.to_string());
        wait_until_finished(&run_store, run_id).await;

        let record = rupu_netflow::land::read_landing_record(&run_store.root, run_id)
            .expect("a run that streamed nothing still gets a record");
        assert_eq!(
            record.status,
            rupu_netflow::land::LandingStatus::Unavailable
        );
        assert_eq!(
            record.reason.as_deref(),
            Some(rupu_netflow::land::NOT_STREAMED_REASON)
        );
        assert!(record.ledgers.is_empty());
        assert!(
            !conn.mirror.netflow_path(run_id).exists(),
            "a section that did not arrive writes no mirrored copy"
        );
        assert!(
            !rupu_netflow::global_netflow_dir(tmp.path())
                .join(format!("{run_id}.jsonl"))
                .exists(),
            "nothing lands for a run whose stream never arrived"
        );
        assert!(fake
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == &ledger_pull_command(run_id)));
    }

    /// The tail stream ENDS (ssh dropped) while the host's record is not yet
    /// terminal: the fallback still pulls the netflow stream, but the run
    /// may still be writing it, so the copy is a snapshot. Its ledgers land,
    /// and the record says `partial` with the reason, so every scope lists
    /// the run incomplete rather than showing a short copy as whole.
    #[tokio::test]
    async fn a_netflow_copy_pulled_before_terminal_lands_partial() {
        let run_id = "run_01NFSNAP";
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"running"}}"#);
        let mut fake = FakeExec::with_cat_stdout(vec![], run_json);
        let begin = format!(r#"{{"kind":"begin","v":1,"run_id":"{run_id}"}}"#);
        let line = format!(
            r#"{{"kind":"line","ledger":"{run_id}","line":{{"type":"dropped","count":1,"ts":"2026-10-14T00:00:00Z"}}}}"#
        );
        fake.cat_netflow_stdout = Some(format!("{begin}\n{line}\n"));
        let exec = std::sync::Arc::new(EndingTailExec(std::sync::Arc::new(fake)));
        let (conn, run_store, tmp) = make_conn(exec);
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();
        conn.spawn_tail_pump(run_id.to_string());
        wait_until_finished(&run_store, run_id).await;

        let record = rupu_netflow::land::read_landing_record(&run_store.root, run_id)
            .expect("the fallback's finish landed a record");
        assert_eq!(record.status, rupu_netflow::land::LandingStatus::Partial);
        assert!(
            record
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("not terminal")),
            "the reason names the non-terminal pull: {:?}",
            record.reason
        );
        assert_eq!(record.ledgers, vec![run_id.to_string()]);
        assert_eq!(
            landed_lines(
                &rupu_netflow::global_netflow_dir(tmp.path()).join(format!("{run_id}.jsonl"))
            ),
            vec![serde_json::json!({"type":"dropped","count":1,"ts":"2026-10-14T00:00:00Z"})],
            "a partial copy still lands what it carried"
        );
    }

    /// A terminal catch-up whose `cat` SUCCEEDS with nothing (the file
    /// vanished between the tail and the pull, or raced a rotation) must not
    /// replace the tailed copy with an empty file — the transcript catch-up
    /// next to it has the same non-empty rule.
    ///
    /// The "tailed copy" is seeded BEFORE the pump is spawned (the mirror run
    /// is created by hand, as the dead-launch test does), so the ordering does
    /// not depend on when a spawned task first runs.
    #[test]
    fn coverage_catch_up_never_truncates_the_tailed_copy_with_an_empty_cat() {
        let run_id = "run_01COVEMPTY";
        let tailed = "{\"ledger\":\"begin\",\"v\":1,\"run_id\":\"run_01COVEMPTY\"}\n";
        let mut fake =
            FakeExec::with_cat_stdout(vec![], r#"{"status":"completed","final_output":"done."}"#);
        fake.cat_coverage_stdout = Some(String::new());
        let fake = std::sync::Arc::new(fake);
        let (conn, store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "sec".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(conn.mirror.create_run(run_id, &conn.host_id, &spec))
            .unwrap();
        let stream = rupu_coverage::stream_path(&store.root, run_id);
        std::fs::write(&stream, tailed).unwrap();
        assert_eq!(
            std::fs::read_to_string(&stream).unwrap(),
            tailed,
            "precondition: the tailed copy is on disk before the pump exists"
        );

        rt.block_on(async {
            conn.spawn_tail_pump(run_id.to_string());
            conn.await_run_mirror(run_id).await;
            let read = conn.unit_coverage(run_id).await.unwrap();
            assert_eq!(
                String::from_utf8(read.bytes).unwrap(),
                tailed,
                "an empty successful cat must leave the tailed copy intact"
            );
            assert!(
                !read.complete,
                "no authoritative replace landed, so the tailed copy is not known complete"
            );
        });
        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c == &ledger_pull_command(run_id)),
            "the catch-up must have run for this to prove anything: {cmds:?}"
        );
    }

    /// `spawn_tail_pump` interpolates the run id unquoted into every remote
    /// command it builds, so an unsafe id must spawn nothing at all: no remote
    /// command, no registered pump, and the (validated-elsewhere) mirror run
    /// is not left `Running`.
    #[test]
    fn spawn_tail_pump_refuses_an_unsafe_run_id() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for bad in ["", "run_x; rm -rf ~", "run_$(id)", "run_a/../b", "run_a\nb"] {
                conn.spawn_tail_pump(bad.to_string());
            }
            // Let anything that WAS spawned run.
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
        });
        assert!(
            fake.commands.lock().unwrap().is_empty(),
            "no remote command may be built from an unsafe id: {:?}",
            fake.commands.lock().unwrap()
        );
        assert!(
            conn.pumps.lock().unwrap().is_empty(),
            "no pump may be registered for an unsafe id"
        );
    }

    /// Wait, on the PAUSED virtual clock, for the pump to move `run_id` out of
    /// `Running`. Returns the virtual time it took, or `None` if it never did
    /// within `bound`. The sleep is what lets tokio auto-advance virtual time
    /// (it jumps to the earliest pending timer, which is the pump's own
    /// `PUMP_POLL_INTERVAL` tick), so `PUMP_STARTUP_DEADLINE` resolves in
    /// milliseconds of real time.
    async fn wait_for_pump_to_finish(
        run_store: &rupu_orchestrator::RunStore,
        run_id: &str,
        bound: std::time::Duration,
    ) -> Option<std::time::Duration> {
        let t0 = tokio::time::Instant::now();
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.status != rupu_orchestrator::RunStatus::Running {
                return Some(t0.elapsed());
            }
            if t0.elapsed() >= bound {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    /// A run whose remote process died before creating ANY of its artifacts
    /// must not leave a tail pump behind.
    ///
    /// `tail -n +1 -F` never exits on its own — it retries missing paths
    /// forever — and `cat run.json` never succeeds for a run directory that
    /// was never created, so before `PUMP_STARTUP_DEADLINE` the pump had NO
    /// reachable exit: it spun indefinitely holding an ssh session and a
    /// remote `tail`. Measured in production: two such pumps outlived their
    /// runs by 3h40m and 1h39m.
    ///
    /// `FakeExec::ok(vec![])` is exactly that host: the tail stream yields no
    /// lines and then pends forever (no `==>` header, because `tail` could
    /// not open any of the four paths and its stderr goes to /dev/null), and
    /// `cat` answers empty stdout. It also leaves `evidence_stdout` unset, so
    /// the run-start probe answers nothing either — a host that cannot say
    /// whether the run started leaves the pump exactly as informed as it was
    /// before the probe existed, and the old bound stands. The pump must give
    /// up at the deadline and finish the run as failed rather than leave it
    /// `Running` forever.
    #[tokio::test(start_paused = true)]
    async fn tail_pump_abandons_a_run_that_never_appears_on_the_host() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let run_id = "run_01TESTPUMPDEAD";
        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "dead-launch".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let took = wait_for_pump_to_finish(
            &run_store,
            run_id,
            PUMP_STARTUP_DEADLINE + std::time::Duration::from_secs(60),
        )
        .await
        .expect(
            "the pump must give up on a run that never appears on the host, \
             not hold its ssh session open forever",
        );

        assert!(
            took >= PUMP_STARTUP_DEADLINE && took < PUMP_STARTUP_DEADLINE + PUMP_POLL_INTERVAL * 5,
            "the pump must give up at the {}s startup deadline; took {}s",
            PUMP_STARTUP_DEADLINE.as_secs(),
            took.as_secs()
        );

        // A run that never started is a failed run, not a running one — the
        // same "never stuck in Running" contract the stream-end fallback has.
        assert_eq!(
            run_store.load(run_id).unwrap().status,
            rupu_orchestrator::RunStatus::Failed
        );

        // And the pump must have deregistered itself, so a later
        // `await_run_mirror` finds nothing to wait for.
        assert!(
            conn.pumps.lock().unwrap().get(run_id).is_none(),
            "the pump must deregister when it gives up"
        );
    }

    /// `rupu run` writes the coverage stream's begin line BEFORE the provider
    /// pre-flight and credential resolution, so a launch that dies right there
    /// leaves a `coverage.jsonl` and nothing else (no transcript, no `run.json`
    /// for an agent run). `tail` still emits a `==>` header for it, but that
    /// header is not evidence the run is alive: counting it would switch the
    /// startup deadline off for exactly the launch the deadline exists to
    /// catch, stranding the ssh session and the mirrored run in `Running` until
    /// `PUMP_MAX_WALL`.
    ///
    /// The tail yields ONLY the coverage header + begin line; the pump must
    /// still abandon at `PUMP_STARTUP_DEADLINE` exactly as it does with no
    /// header at all, and the begin line it did receive stays mirrored.
    #[tokio::test(start_paused = true)]
    async fn tail_pump_abandons_a_launch_that_only_left_a_coverage_header() {
        let run_id = "run_01TESTPUMPCOV";
        let fake = std::sync::Arc::new(FakeExec::ok(vec![
            format!("==> /home/ci/.rupu/runs/{run_id}/coverage.jsonl <=="),
            format!(r#"{{"ledger":"begin","v":1,"run_id":"{run_id}"}}"#),
        ]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "died-before-preflight".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let took = wait_for_pump_to_finish(
            &run_store,
            run_id,
            PUMP_STARTUP_DEADLINE + std::time::Duration::from_secs(60),
        )
        .await
        .expect(
            "a coverage header alone must not count as a sign of life; the \
             pump must give up at the startup deadline",
        );

        assert!(
            took >= PUMP_STARTUP_DEADLINE && took < PUMP_STARTUP_DEADLINE + PUMP_POLL_INTERVAL * 5,
            "the pump must give up at the {}s startup deadline; took {}s",
            PUMP_STARTUP_DEADLINE.as_secs(),
            took.as_secs()
        );
        assert_eq!(
            run_store.load(run_id).unwrap().status,
            rupu_orchestrator::RunStatus::Failed
        );
        assert!(
            conn.pumps.lock().unwrap().get(run_id).is_none(),
            "the pump must deregister when it gives up"
        );
        // The begin line the tail did deliver was still routed to the mirror.
        assert!(
            std::fs::read_to_string(conn.mirror.coverage_path(run_id))
                .unwrap_or_default()
                .contains(r#""ledger":"begin""#),
            "coverage lines are still mirrored even though the header is not a sign of life"
        );
    }

    /// The startup deadline must bound only the NEVER-SEEN case. A run whose
    /// artifacts `tail` actually opened has demonstrably started, so the pump
    /// keeps mirroring it past the deadline — cutting it off there would be
    /// the same class of bug as the 60 s poll budget #649 removed, one layer
    /// down.
    ///
    /// Here `tail` emits a `==>` header (so the run is seen) but `run.json` is
    /// never readable, so the deadline is the ONLY thing that could end this
    /// pump. It must not.
    #[tokio::test(start_paused = true)]
    async fn tail_pump_keeps_mirroring_a_run_it_has_seen_past_the_startup_deadline() {
        let run_id = "run_01TESTPUMPSEEN";
        let fake = std::sync::Arc::new(FakeExec::ok(vec![format!(
            "==> /home/ci/.rupu/transcripts/{run_id}.jsonl <=="
        )]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "slow-but-alive".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let gave_up = wait_for_pump_to_finish(
            &run_store,
            run_id,
            PUMP_STARTUP_DEADLINE + std::time::Duration::from_secs(120),
        )
        .await;

        assert!(
            gave_up.is_none(),
            "a run the pump has already seen on the host must not be \
             abandoned at the startup deadline (gave up after {:?})",
            gave_up
        );
    }

    /// The pump's two PASSIVE signals are not proof a run started, and the
    /// startup deadline must not fire on their absence alone.
    ///
    /// `run.json` for an agent run is written only when the agent FINISHES,
    /// and the `==>` header only appears if the transcript landed at the one
    /// `$HOME/.rupu/transcripts/` path this pump tails — a staged workspace
    /// carrying its own `.rupu/` puts it somewhere else entirely. So a
    /// healthy long placed run can show NEITHER for hours. Here the host,
    /// asked directly, says the run started; the pump must keep mirroring.
    ///
    /// Without the probe this test is `tail_pump_abandons_a_run_that_never_
    /// appears_on_the_host` with a live run underneath it — which is exactly
    /// what shipped.
    #[tokio::test(start_paused = true)]
    async fn tail_pump_keeps_mirroring_a_run_the_host_says_started() {
        let mut fake = FakeExec::ok(vec![]);
        fake.evidence_stdout = Some(RUN_START_EVIDENCE_YES.into());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let run_id = "run_01TESTPUMPALIVE";
        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "alive-but-quiet".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let gave_up = wait_for_pump_to_finish(
            &run_store,
            run_id,
            PUMP_STARTUP_DEADLINE + std::time::Duration::from_secs(600),
        )
        .await;

        assert!(
            gave_up.is_none(),
            "a run the host reports as started must not be abandoned at the \
             startup deadline (gave up after {gave_up:?})"
        );
        assert!(
            fake.commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("if [ -s ")),
            "the pump must ask the host whether the run started before \
             abandoning it"
        );
    }

    /// …but "started" is not a licence to run forever. A run that started and
    /// was then killed without writing a terminal `run.json` can still end no
    /// arm of this loop, so `PUMP_MAX_WALL` is the backstop that keeps the
    /// #655 guarantee — no pump outlives every possible run — while the
    /// startup deadline stops firing on healthy work.
    #[tokio::test(start_paused = true)]
    async fn tail_pump_gives_up_at_the_wall_cap_even_after_evidence_of_a_start() {
        let mut fake = FakeExec::ok(vec![]);
        fake.evidence_stdout = Some(RUN_START_EVIDENCE_YES.into());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let run_id = "run_01TESTPUMPWALL";
        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "started-then-killed".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let took = wait_for_pump_to_finish(
            &run_store,
            run_id,
            PUMP_MAX_WALL + std::time::Duration::from_secs(300),
        )
        .await
        .expect("the wall cap must eventually end a pump that never sees terminal");

        assert!(
            took >= PUMP_STARTUP_DEADLINE * 2,
            "the wall cap, not the startup deadline, must be what fired; \
             took {}s",
            took.as_secs()
        );
        assert!(
            took >= PUMP_MAX_WALL,
            "and it must be the full wall budget; took {}s",
            took.as_secs()
        );
    }

    /// The evidence probe must not be able to see its own shadow.
    ///
    /// The shell running the probe carries the pattern in its own command
    /// line, so a literal `--run-id <id>` in the `pgrep` pattern would match
    /// the probe itself and report every dead run as alive — turning the
    /// whole signal into a constant `true`. The `[-]` character class is what
    /// prevents that, and it is invisible enough to delete by accident.
    ///
    /// Equally load-bearing in the other direction: the run DIRECTORY and
    /// `launch.log` are created by `detach_launch` BEFORE the remote `rupu`
    /// runs, so neither may be evidence of anything.
    #[test]
    fn start_evidence_cmd_cannot_match_itself_or_the_launch_wrapper() {
        let cmd = remote_start_evidence_cmd("run_01ABC");

        // The self-match guard.
        assert!(
            cmd.contains("[-]-run-id run_01ABC"),
            "the pgrep pattern must use the [-] guard: {cmd}"
        );
        assert!(
            !cmd.contains("--run-id run_01ABC"),
            "a literal --run-id would make the probe match its own shell: {cmd}"
        );

        // The real evidence.
        assert!(cmd.contains("$HOME/.rupu/transcripts/run_01ABC.jsonl"));
        assert!(cmd.contains("$HOME/.rupu/runs/run_01ABC/run.json"));
        assert!(cmd.contains("$HOME/.rupu/runs/run_01ABC/events.jsonl"));
        assert!(cmd.contains("$HOME/.rupu/runs/run_01ABC/step_results.jsonl"));

        // Not evidence: the launch wrapper creates both of these itself.
        assert!(
            !cmd.contains("launch.log"),
            "launch.log is created by the launch wrapper, not by a started \
             run: {cmd}"
        );
        assert!(
            !cmd.contains("-d $HOME/.rupu/runs/run_01ABC"),
            "the run directory is created by the launch wrapper: {cmd}"
        );

        // Answers on stdout, always exit 0 — so a dead ssh is not mistaken
        // for a dead launch.
        assert!(cmd.contains(RUN_START_EVIDENCE_YES));
        assert!(cmd.contains(RUN_START_EVIDENCE_NO));
    }

    /// Only the two expected tokens are answers. Everything else — an empty
    /// reply, a shell that printed something unexpected, an ssh that never
    /// connected — is `Unknown`, never `NoTrace`: only `NoTrace` licenses a
    /// caller to blame the launch.
    #[tokio::test]
    async fn run_start_evidence_never_reads_silence_as_a_dead_launch() {
        for (answer, want) in [
            (Some(RUN_START_EVIDENCE_YES), RunStartEvidence::Started),
            (Some(RUN_START_EVIDENCE_NO), RunStartEvidence::NoTrace),
            (Some("something else entirely"), RunStartEvidence::Unknown),
            (None, RunStartEvidence::Unknown),
        ] {
            let mut fake = FakeExec::ok(vec![]);
            fake.evidence_stdout = answer.map(str::to_string);
            let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(fake));
            assert_eq!(
                conn.run_start_evidence("run_01ABC").await,
                want,
                "answer {answer:?}"
            );
        }

        // An unreachable host is not a dead launch either.
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(FakeExec::offline("no route")));
        assert_eq!(
            conn.run_start_evidence("run_01ABC").await,
            RunStartEvidence::Unknown
        );

        // And a run id that could break out of the unquoted $HOME paths is
        // never interpolated at all.
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(FakeExec::ok(vec![])));
        assert_eq!(
            conn.run_start_evidence("run_01ABC; rm -rf /").await,
            RunStartEvidence::Unknown
        );
    }

    /// Mirroring a tailed line awaits the blocking pool, so the pump yields
    /// between lines. Every line already buffered must still land before a
    /// terminal probe (here the dispatcher's nudge, and the interval's first
    /// tick) tears the stream down: events have no terminal catch-up, so a
    /// line dropped with the stream is lost for good.
    #[tokio::test]
    async fn tail_pump_mirrors_every_buffered_line_before_finalizing() {
        const EVENTS: usize = 200;
        let run_id = "run_01PUMPBURST";
        let mut tail_lines = vec![format!("==> /home/ci/.rupu/runs/{run_id}/events.jsonl <==")];
        tail_lines
            .extend((0..EVENTS).map(|i| format!(r#"{{"type":"step_started","step":"s{i}"}}"#)));
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"completed"}}"#);
        let fake = std::sync::Arc::new(FakeExec::with_cat_stdout(tail_lines.clone(), run_json));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());
        conn.await_run_mirror(run_id).await;

        assert_eq!(
            run_store.load(run_id).unwrap().status,
            rupu_orchestrator::RunStatus::Completed
        );
        let events = std::fs::read_to_string(run_store.events_path(run_id)).unwrap_or_default();
        assert_eq!(
            events.lines().collect::<Vec<_>>(),
            tail_lines[1..],
            "every buffered event line is mirrored, in order, before the run finishes"
        );
    }

    /// A placed agent run's only content is its transcript, which lives
    /// OUTSIDE the run directory (`$HOME/.rupu/transcripts/<run_id>.jsonl`).
    /// The pump must (1) tail it, (2) route its lines to the mirrored
    /// transcript file — NOT misfile them into events.jsonl — and (3) leave
    /// event lines out of the transcript. On finish, the mirror synthesizes
    /// a single `"agent"` step-result row pointing at the mirrored copy so
    /// `/api/runs/:id` (steps) and the run graph can actually reach it.
    ///
    /// `cat_transcript_stdout` is deliberately unset: the mirrored content
    /// must arrive via the tail path alone, so this test isolates routing
    /// from the terminal catch-up (covered separately below).
    #[tokio::test]
    async fn tail_pump_mirrors_transcript_lines_as_transcript_not_events() {
        let run_id = "run_01TESTPUMP02";
        let event_json = r#"{"type":"step_started","step":"s1"}"#;
        let t1 = r#"{"type":"run_start","agent":"reviewer"}"#;
        let t2 = r#"{"type":"assistant_message","content":"hi"}"#;
        let tail_lines = vec![
            format!("==> /home/ci/.rupu/runs/{run_id}/events.jsonl <=="),
            event_json.to_string(),
            format!("==> /home/ci/.rupu/transcripts/{run_id}.jsonl <=="),
            t1.to_string(),
            t2.to_string(),
        ];
        let run_json =
            format!(r#"{{"run_id":"{run_id}","status":"completed","final_output":"done"}}"#);

        let fake = std::sync::Arc::new(FakeExec::with_cat_stdout(tail_lines, run_json));
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));

        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "reviewer".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.status != rupu_orchestrator::RunStatus::Running {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for pump; status={:?}", rec.status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // The terminal `run.json` is mirrored before the transcript catch-up
        // and `finish`: wait for finish's step-result row before reading
        // what it leaves behind.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while run_store.read_step_results(run_id).unwrap().is_empty()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Transcript lines land in the mirrored transcript, next to the runs
        // dir the way the coordinator's own layout puts them.
        let transcript_path = tmp
            .path()
            .join("transcripts")
            .join(format!("{run_id}.jsonl"));
        let transcript = std::fs::read_to_string(&transcript_path).unwrap_or_default();
        assert!(
            transcript.contains(t1) && transcript.contains(t2),
            "expected transcript lines in {transcript_path:?}, got: {transcript:?}"
        );
        assert!(
            !transcript.contains(event_json),
            "event line must not be misfiled into the transcript: {transcript:?}"
        );

        // Event line lands in events.jsonl; transcript lines must not.
        let events = std::fs::read_to_string(run_store.events_path(run_id)).unwrap_or_default();
        assert!(
            events.contains(event_json),
            "expected event line in events.jsonl, got: {events:?}"
        );
        assert!(
            !events.contains(t1) && !events.contains(t2),
            "transcript lines must not be misfiled into events.jsonl: {events:?}"
        );

        // Reachability: finish synthesized exactly one "agent" step-result row
        // pointing at the mirrored copy — this is what /api/runs/:id `steps`
        // and the run graph's transcript panel read.
        let steps = run_store.read_step_results(run_id).unwrap();
        assert_eq!(steps.len(), 1, "expected one synthesized step result");
        assert_eq!(steps[0].step_id, "agent");
        assert_eq!(steps[0].transcript_path, transcript_path);
        assert!(steps[0].success);
    }

    /// A run with no transcript (the workflow case, or an agent that died
    /// before writing one) must still mirror its other artifacts — `tail -F`
    /// on a not-yet-existing path is expected, not fatal. The pump must also
    /// actually ASK for the transcript path (it's in the tail command), or
    /// the whole feature is silently absent.
    #[tokio::test]
    async fn tail_pump_without_transcript_still_mirrors_other_artifacts() {
        let run_id = "run_01TESTPUMP03";
        let event_json = r#"{"type":"step_started","step":"s1"}"#;
        let tail_lines = vec![
            format!("==> /home/ci/.rupu/runs/{run_id}/events.jsonl <=="),
            event_json.to_string(),
        ];
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"completed"}}"#);

        let fake = std::sync::Arc::new(FakeExec::with_cat_stdout(tail_lines, run_json));
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));

        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Workflow,
            name: "deploy".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.status == rupu_orchestrator::RunStatus::Completed {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for pump; status={:?}", rec.status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // The other artifacts still mirror.
        let events = std::fs::read_to_string(run_store.events_path(run_id)).unwrap_or_default();
        assert!(
            events.contains(event_json),
            "events must mirror: {events:?}"
        );

        // The tail command must include the transcript path (proves the pump
        // asks for it at all), with the run_id concatenated bare — the
        // [A-Za-z0-9_]-only invariant that keeps the raw command injection-safe.
        let commands = fake.commands.lock().unwrap().clone();
        let tail = commands
            .iter()
            .find(|c| c.starts_with("tail "))
            .expect("tail command recorded");
        assert!(
            tail.contains(&format!("$HOME/.rupu/transcripts/{run_id}.jsonl")),
            "tail must include the transcript path, got: {tail}"
        );

        // No transcript existed → nothing mirrored, nothing synthesized.
        let transcript_path = tmp
            .path()
            .join("transcripts")
            .join(format!("{run_id}.jsonl"));
        assert!(
            !transcript_path.exists(),
            "no transcript must be created when the remote never had one"
        );
        let steps = run_store.read_step_results(run_id).unwrap();
        assert!(
            steps.is_empty(),
            "no step result must be synthesized without a transcript: {steps:?}"
        );
    }

    /// Terminal catch-up: the pump's select loop can be torn down with
    /// transcript lines still buffered in the tail stream. On terminal
    /// detection, a one-shot `cat` of the remote transcript must REPLACE the
    /// (possibly partial) tailed copy with the complete content — never leave
    /// a truncated transcript that looks complete, and never duplicate the
    /// lines the tail already delivered.
    #[tokio::test]
    async fn tail_pump_terminal_cat_replaces_partial_transcript() {
        let run_id = "run_01TESTPUMP04";
        let l1 = r#"{"type":"run_start","agent":"reviewer"}"#;
        let l2 = r#"{"type":"assistant_message","content":"mid"}"#;
        let l3 = r#"{"type":"run_complete","status":"ok"}"#;
        // The tail only ever delivers l1 — l2/l3 are "still buffered".
        let tail_lines = vec![
            format!("==> /home/ci/.rupu/transcripts/{run_id}.jsonl <=="),
            l1.to_string(),
        ];
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"completed"}}"#);
        let full_transcript = format!("{l1}\n{l2}\n{l3}\n");

        let mut fake = FakeExec::with_cat_stdout(tail_lines, run_json);
        fake.cat_transcript_stdout = Some(full_transcript.clone());
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));

        let spec = crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "reviewer".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };
        conn.mirror
            .create_run(run_id, &conn.host_id, &spec)
            .await
            .unwrap();

        conn.spawn_tail_pump(run_id.to_string());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.status == rupu_orchestrator::RunStatus::Completed {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for pump; status={:?}", rec.status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let transcript_path = tmp
            .path()
            .join("transcripts")
            .join(format!("{run_id}.jsonl"));
        let transcript = std::fs::read_to_string(&transcript_path).unwrap_or_default();
        assert_eq!(
            transcript, full_transcript,
            "terminal cat must replace the partial tailed copy with the \
             complete remote content, without duplicating l1"
        );
    }

    /// Poll (real clock, 2 s ceiling) until the pump has finished the run.
    async fn wait_until_finished(run_store: &rupu_orchestrator::RunStore, run_id: &str) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.status != rupu_orchestrator::RunStatus::Running {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for pump; status={:?}", rec.status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    const USAGE_ROW_1: &str =
        r#"{"id":"01J0000000000000000000USG1","step_id":"s1","input_tokens":10}"#;
    const USAGE_ROW_LATE: &str =
        r#"{"id":"01J0000000000000000000USG2","step_id":"s2","input_tokens":20}"#;

    /// Terminal ledger pull: the tail stream delivered only the first usage
    /// row (the second was written inside the last poll interval, so it is
    /// still "buffered" / never arrived). On terminal detection the remote
    /// `usage.jsonl` is `cat`ed and REPLACES the tailed copy — exactly the two
    /// rows, the first NOT duplicated. Whichever of the tail arm and the
    /// terminal probe runs first, the end state is the same.
    #[tokio::test]
    async fn tail_pump_terminal_ledger_pull_recovers_a_late_row_without_duplicates() {
        let run_id = "run_01USAGEPULL1";
        let tail_lines = vec![
            format!("==> /home/ci/.rupu/runs/{run_id}/usage.jsonl <=="),
            USAGE_ROW_1.to_string(),
        ];
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"completed"}}"#);
        let mut fake = FakeExec::with_cat_stdout(tail_lines, run_json);
        fake.cat_usage_stdout = Some(format!("{USAGE_ROW_1}\n{USAGE_ROW_LATE}\n"));
        let fake = std::sync::Arc::new(fake);
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();
        conn.spawn_tail_pump(run_id.to_string());
        wait_until_finished(&run_store, run_id).await;

        let ledger = std::fs::read_to_string(run_store.usage_ledger_path(run_id)).unwrap();
        assert_eq!(
            ledger.lines().collect::<Vec<_>>(),
            vec![USAGE_ROW_1, USAGE_ROW_LATE],
            "the mirrored ledger must be the remote's, with no duplicated row"
        );
        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c == &ledger_pull_command(run_id)),
            "the terminal pull must cat the remote ledger: {cmds:?}"
        );
    }

    /// The pull REPLACES rather than appends, and does so by rename: a stale
    /// mirrored row the remote no longer has is gone, and the file gets a new
    /// inode (the usage fold reads that as a reset and rebuilds).
    #[cfg(unix)]
    #[tokio::test]
    async fn tail_pump_terminal_ledger_pull_swaps_the_file_atomically() {
        use std::os::unix::fs::MetadataExt as _;
        let run_id = "run_01USAGEPULL2";
        let stale = r#"{"id":"01J0000000000000000000STAL","step_id":"gone","input_tokens":1}"#;
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"completed"}}"#);
        let mut fake = FakeExec::with_cat_stdout(vec![], run_json);
        fake.cat_usage_stdout = Some(format!("{USAGE_ROW_1}\n{USAGE_ROW_LATE}\n"));
        let (conn, run_store, tmp) = make_conn(std::sync::Arc::new(fake));
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();
        // What an earlier tail delivered: row 1 plus a row the remote lacks.
        for row in [USAGE_ROW_1, stale] {
            conn.mirror
                .append(run_id, &conn.host_id, ArtifactFile::Usage, row)
                .await
                .unwrap();
        }
        let ledger = run_store.usage_ledger_path(run_id);
        let inode_before = std::fs::metadata(&ledger).unwrap().ino();

        conn.spawn_tail_pump(run_id.to_string());
        wait_until_finished(&run_store, run_id).await;

        let after = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(
            after.lines().collect::<Vec<_>>(),
            vec![USAGE_ROW_1, USAGE_ROW_LATE],
            "replace, not append: the stale row must be gone"
        );
        assert_ne!(
            std::fs::metadata(&ledger).unwrap().ino(),
            inode_before,
            "the ledger must be swapped by rename (new inode), not rewritten in place"
        );
        // No temp file left behind in the run directory.
        let run_dir = ledger.parent().unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(run_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
        drop(tmp);
    }

    /// If the terminal `cat` returns nothing (no remote ledger, or the read
    /// failed) the mirrored copy is left exactly as the tail built it.
    #[cfg(unix)]
    #[tokio::test]
    async fn tail_pump_terminal_ledger_pull_leaves_the_mirror_alone_on_an_empty_answer() {
        use std::os::unix::fs::MetadataExt as _;
        let run_id = "run_01USAGEPULL3";
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"completed"}}"#);
        // `cat_usage_stdout` unset → the ledger cat answers with nothing.
        let fake = FakeExec::with_cat_stdout(vec![], run_json);
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::new(fake));
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();
        conn.mirror
            .append(run_id, &conn.host_id, ArtifactFile::Usage, USAGE_ROW_1)
            .await
            .unwrap();
        let ledger = run_store.usage_ledger_path(run_id);
        let inode_before = std::fs::metadata(&ledger).unwrap().ino();

        conn.spawn_tail_pump(run_id.to_string());
        wait_until_finished(&run_store, run_id).await;

        assert_eq!(
            std::fs::read_to_string(&ledger).unwrap(),
            format!("{USAGE_ROW_1}\n"),
            "an empty terminal answer must not wipe the tailed ledger"
        );
        assert_eq!(std::fs::metadata(&ledger).unwrap().ino(), inode_before);
    }

    /// The same authoritative pull runs on the pump's other terminal edge:
    /// the tail stream ENDS (ssh dropped) before a terminal `run.json` was
    /// ever observed, and the best-effort final cat + finish takes over.
    #[tokio::test]
    async fn tail_pump_stream_end_fallback_also_pulls_the_ledger() {
        /// A `FakeExec` whose tail stream is finite: it ends after its lines.
        struct EndingTailExec(std::sync::Arc<FakeExec>);

        #[async_trait::async_trait]
        impl RemoteExec for EndingTailExec {
            async fn run(&self, c: &str) -> Result<RemoteOutput, RemoteExecError> {
                self.0.run(c).await
            }
            fn spawn_lines(&self, c: &str) -> Result<LineStream, RemoteExecError> {
                self.0.commands.lock().unwrap().push(c.to_string());
                let lines: Vec<std::io::Result<String>> =
                    self.0.tail_lines.iter().cloned().map(Ok).collect();
                Ok(Box::pin(futures_util::stream::iter(lines)))
            }
            async fn run_bytes(
                &self,
                c: &str,
                stdin: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                self.0.run_bytes(c, stdin).await
            }
        }

        let run_id = "run_01USAGEPULL4";
        let tail_lines = vec![
            format!("==> /home/ci/.rupu/runs/{run_id}/usage.jsonl <=="),
            USAGE_ROW_1.to_string(),
        ];
        // A non-terminal run.json: only the stream-end fallback can finish
        // this run (as "failed"), so the ledger pull under test is that one.
        let run_json = format!(r#"{{"run_id":"{run_id}","status":"running"}}"#);
        let mut fake = FakeExec::with_cat_stdout(tail_lines, run_json);
        fake.cat_usage_stdout = Some(format!("{USAGE_ROW_1}\n{USAGE_ROW_LATE}\n"));
        let exec = std::sync::Arc::new(EndingTailExec(std::sync::Arc::new(fake)));
        let (conn, run_store, _tmp) = make_conn(exec);
        conn.mirror
            .create_run(run_id, &conn.host_id, &workflow_spec())
            .await
            .unwrap();
        conn.spawn_tail_pump(run_id.to_string());
        wait_until_finished(&run_store, run_id).await;

        assert_eq!(
            run_store.load(run_id).unwrap().status,
            rupu_orchestrator::RunStatus::Failed,
            "the fallback finishes a never-terminal run as failed"
        );
        let ledger = std::fs::read_to_string(run_store.usage_ledger_path(run_id)).unwrap();
        assert_eq!(
            ledger.lines().collect::<Vec<_>>(),
            vec![USAGE_ROW_1, USAGE_ROW_LATE]
        );
    }

    /// Wraps a [`FakeExec`] and records the MIRRORED run's status each time
    /// the pump `cat`s the remote ledger — the pull runs right before its
    /// replace, so a terminal status here means a reader could already see
    /// "terminal" beside the tailed (short) ledger, and the usage fold would
    /// seal on it.
    ///
    /// `cat run.json` answers `run_json`, set once the mirror record exists
    /// (the body is derived from it — see [`remote_run_json`]). In `fallback`
    /// mode the tail stream ENDS after its lines, and `cat run.json` answers
    /// `run_json_after_end` once it has — so only the stream-end fallback can
    /// ever see the run terminal, whatever order the pump's `select!` takes.
    struct LedgerOrderExec {
        inner: FakeExec,
        store: std::sync::OnceLock<std::sync::Arc<rupu_orchestrator::RunStore>>,
        run_id: &'static str,
        seen: std::sync::Mutex<Vec<rupu_orchestrator::RunStatus>>,
        run_json: std::sync::OnceLock<String>,
        fallback: bool,
        run_json_after_end: std::sync::OnceLock<String>,
        ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl LedgerOrderExec {
        fn new(inner: FakeExec, run_id: &'static str, fallback: bool) -> Self {
            Self {
                inner,
                store: std::sync::OnceLock::new(),
                run_id,
                seen: Default::default(),
                run_json: std::sync::OnceLock::new(),
                fallback,
                run_json_after_end: std::sync::OnceLock::new(),
                ended: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl RemoteExec for LedgerOrderExec {
        async fn run(&self, c: &str) -> Result<RemoteOutput, RemoteExecError> {
            if c.starts_with(LEDGER_PULL_PREFIX) {
                if let Some(store) = self.store.get() {
                    let status = store.load(self.run_id).unwrap().status;
                    self.seen.lock().unwrap().push(status);
                }
            }
            if c.starts_with("cat ") && c.ends_with("/run.json") {
                self.inner.commands.lock().unwrap().push(c.to_string());
                let ended = self.ended.load(std::sync::atomic::Ordering::SeqCst);
                let after_end = ended.then(|| self.run_json_after_end.get()).flatten();
                return Ok(RemoteOutput {
                    stdout: after_end
                        .or(self.run_json.get())
                        .cloned()
                        .unwrap_or_default(),
                    stderr: String::new(),
                    success: true,
                });
            }
            self.inner.run(c).await
        }
        fn spawn_lines(&self, c: &str) -> Result<LineStream, RemoteExecError> {
            if !self.fallback {
                return self.inner.spawn_lines(c);
            }
            self.inner.commands.lock().unwrap().push(c.to_string());
            let lines: Vec<std::io::Result<String>> =
                self.inner.tail_lines.iter().cloned().map(Ok).collect();
            let ended = std::sync::Arc::clone(&self.ended);
            let end = futures_util::stream::poll_fn(move |_| {
                ended.store(true, std::sync::atomic::Ordering::SeqCst);
                Poll::Ready(None::<std::io::Result<String>>)
            });
            Ok(Box::pin(futures_util::stream::iter(lines).chain(end)))
        }
        async fn run_bytes(
            &self,
            c: &str,
            stdin: Option<Vec<u8>>,
        ) -> Result<Vec<u8>, RemoteExecError> {
            self.inner.run_bytes(c, stdin).await
        }
    }

    /// The terminal ledger replace lands BEFORE the terminal `run.json` is
    /// mirrored — on the interval arm (tail never ends, so only the terminal
    /// probe can finalize) and on the stream-end fallback — so no reader can
    /// see the run terminal next to the short tailed ledger.
    #[tokio::test]
    async fn tail_pump_replaces_the_ledger_before_mirroring_the_terminal_record() {
        use rupu_orchestrator::RunStatus;
        for (run_id, fallback) in [("run_01USAGEORD1", false), ("run_01USAGEORD2", true)] {
            let tail_lines = vec![
                format!("==> /home/ci/.rupu/runs/{run_id}/usage.jsonl <=="),
                USAGE_ROW_1.to_string(),
            ];
            let mut fake = FakeExec::ok(tail_lines);
            fake.cat_usage_stdout = Some(format!("{USAGE_ROW_1}\n{USAGE_ROW_LATE}\n"));
            let exec = std::sync::Arc::new(LedgerOrderExec::new(fake, run_id, fallback));
            let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
            conn.mirror
                .create_run(run_id, &conn.host_id, &workflow_spec())
                .await
                .unwrap();
            let _ = exec.store.set(std::sync::Arc::clone(&run_store));
            let terminal = remote_run_json(&run_store, run_id, RunStatus::Completed, None);
            if fallback {
                let running = remote_run_json(&run_store, run_id, RunStatus::Running, None);
                let _ = exec.run_json.set(running);
                let _ = exec.run_json_after_end.set(terminal);
            } else {
                let _ = exec.run_json.set(terminal);
            }
            conn.spawn_tail_pump(run_id.to_string());
            wait_until_finished(&run_store, run_id).await;

            assert_eq!(
                run_store.load(run_id).unwrap().status,
                RunStatus::Completed,
                "fallback={fallback}: finalized from the terminal record"
            );
            let seen = exec.seen.lock().unwrap().clone();
            assert_eq!(
                seen.len(),
                1,
                "fallback={fallback}: one ledger pull: {seen:?}"
            );
            assert!(
                !seen[0].is_terminal(),
                "fallback={fallback}: the mirrored run was already {:?} when the \
                 ledger was pulled — a reader could seal on the short ledger",
                seen[0]
            );
            let ledger = std::fs::read_to_string(run_store.usage_ledger_path(run_id)).unwrap();
            assert_eq!(
                ledger.lines().collect::<Vec<_>>(),
                vec![USAGE_ROW_1, USAGE_ROW_LATE],
                "fallback={fallback}"
            );
        }
    }

    /// Reproduces the live-host truncation: the dispatching process is the
    /// `rupu workflow run` CLI, which exits the moment its `get_run` poll
    /// sees terminal — and the tail pump is a `tokio::spawn`ed task in that
    /// process, killed mid-flight (mid-`cat`, on the real host). The earlier
    /// pump tests cannot see this because nothing there tears the runtime
    /// down.
    ///
    /// So this test owns its runtime and drops it. Inside `block_on` it runs
    /// exactly the dispatcher's sequence (`launch_agent` → poll `get_run`
    /// until terminal → `await_run_mirror`), then drops the runtime — the
    /// process exit — and asserts ON DISK, after teardown, that the mirrored
    /// transcript ends with the terminal event.
    ///
    /// Two details make the reproduction honest rather than lucky:
    ///  - the tail delivers NOTHING (`tail_lines` empty): every transcript
    ///    byte must come from the pump's terminal `cat`, which is exactly the
    ///    work that was being killed;
    ///  - that `cat` is slow (150 ms), so without the join the runtime drops
    ///    while the pump is inside it. On a current-thread runtime the pump
    ///    only progresses while the driving future is suspended — without
    ///    `await_run_mirror` yielding, it never even starts.
    ///
    /// Without the join this fails on the file being absent; with it, the
    /// join is what keeps the "process" alive until the copy is complete.
    #[test]
    fn dispatching_process_teardown_keeps_mirrored_transcript_complete() {
        let l1 = r#"{"type":"run_start","agent":"reviewer"}"#;
        let l2 = r#"{"type":"assistant_message","content":"done."}"#;
        let l3 = r#"{"type":"run_complete","status":"ok","total_tokens":5039}"#;
        let full_transcript = format!("{l1}\n{l2}\n{l3}\n");

        let mut fake =
            FakeExec::with_cat_stdout(vec![], r#"{"status":"completed","final_output":"done."}"#);
        fake.cat_transcript_stdout = Some(full_transcript.clone());
        fake.cat_transcript_delay = Some(std::time::Duration::from_millis(150));
        fake.show_stdout = Some(
            r#"{"item":{"run":{"status":"completed","final_output":"done."},"steps":[],"usage":{}}}"#
                .to_string(),
        );
        let fake = std::sync::Arc::new(fake);
        let (conn, _run_store, tmp) = make_conn(std::sync::Arc::clone(&fake));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // The dispatcher's sequence, verbatim in shape.
        let run_id = rt.block_on(async {
            let run_id = conn
                .launch_agent(crate::agent_launcher::AgentLaunchRequest {
                    model: None,
                    provider: None,
                    continue_from: None,
                    codename: None,
                    agent: "reviewer".into(),
                    prompt: Some("go".into()),
                    mode: None,
                    target: None,
                    working_dir: None,
                    run_id: None,
                    findings_profile: None,
                    engagement_profiles: Vec::new(),
                    skills: Vec::new(),
                    preload_skills: Vec::new(),
                    skill_bundle: None,
                    messaging: Default::default(),
                })
                .await
                .expect("launch_agent");
            loop {
                let rec = conn.get_run(&run_id).await.expect("get_run");
                if is_terminal_status(rec["run"]["status"].as_str().unwrap_or("")) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            conn.await_run_mirror(&run_id).await;
            run_id
        });

        // The CLI process exits here: every spawned task dies with the runtime.
        drop(rt);

        let transcript_path = tmp
            .path()
            .join("transcripts")
            .join(format!("{run_id}.jsonl"));
        let transcript = std::fs::read_to_string(&transcript_path).unwrap_or_default();
        assert_eq!(
            transcript, full_transcript,
            "mirrored transcript must be complete on disk after the dispatching \
             process tears down; got {transcript:?}"
        );
        assert!(
            transcript.trim_end().ends_with(l3),
            "mirrored transcript must end with the terminal run_complete event"
        );
    }

    // ── Launch cwd + launch-log tests ────────────────────────────────────────
    //
    // Two defects in one family — work dispatched correctly, then the remote
    // process launched without the context it was prepared for:
    //  (1) `working_dir` was threaded through the launch request and never
    //      read, so the remote `rupu run` executed in the login `$HOME` and a
    //      `workspace: sync` step's delta came from a dir the agent never
    //      touched;
    //  (2) the detached command sent stderr to `/dev/null`, so a launch that
    //      died instantly left no trace anywhere.

    const STAGED_WD: &str = "/cache/workspace-sync/01J/work";

    #[test]
    fn is_safe_run_id_accepts_minted_ids_and_rejects_metacharacters() {
        assert!(is_safe_run_id(&format!("run_{}", Ulid::new())));
        assert!(is_safe_run_id("run_01HXYZ_ok"));
        for bad in [
            "",
            "run_01X;x",
            "run 01X",
            "run_01X/..",
            "run_$HOME",
            "run_01X\n",
            "run_`id`",
        ] {
            assert!(!is_safe_run_id(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn detach_launch_cds_into_working_dir_before_setsid() {
        let cmd = SshHostConnector::detach_launch("'rupu' 'run' 'a'", "run_01X", Some(STAGED_WD))
            .unwrap();
        assert!(
            cmd.contains("command -v setsid"),
            "launch must probe for setsid before choosing a detach method: {cmd}"
        );
        let cd = cmd
            .find(&format!("cd '{STAGED_WD}' && "))
            .unwrap_or_else(|| panic!("launch must cd into the staged dir: {cmd}"));
        let setsid = cmd
            .find("setsid 'rupu' 'run' 'a'")
            .unwrap_or_else(|| panic!("launch must still offer detach via setsid: {cmd}"));
        let nohup = cmd.find("nohup 'rupu' 'run' 'a'").unwrap_or_else(|| {
            panic!("launch must fall back to nohup when setsid is absent (macOS): {cmd}")
        });
        assert!(cd < setsid, "cd must precede the launch: {cmd}");
        assert!(cd < nohup, "cd must precede the launch: {cmd}");
    }

    #[test]
    fn detach_launch_without_working_dir_emits_no_cd() {
        let cmd = SshHostConnector::detach_launch("'rupu' 'run' 'a'", "run_01X", None).unwrap();
        assert!(
            !cmd.contains("cd "),
            "self-contained launch must keep the login cwd: {cmd}"
        );
        assert!(
            cmd.contains("command -v setsid"),
            "launch must probe for setsid before choosing a detach method: {cmd}"
        );
        assert!(
            cmd.contains("setsid 'rupu' 'run' 'a' </dev/null >/dev/null"),
            "setsid branch shape must be present: {cmd}"
        );
        assert!(
            cmd.contains("nohup 'rupu' 'run' 'a' </dev/null >/dev/null"),
            "nohup fallback branch must be present (macOS has no setsid): {cmd}"
        );
    }

    #[test]
    fn detach_launch_quotes_hostile_working_dir_inert() {
        // Every metacharacter class in one value: single quote + terminator,
        // comment, both substitution forms, double quotes, newline, a
        // redirection, a glob, spaces.
        let hostile = "/tmp/x'; rm -rf / #$(id)`id` \"q\"\nnext >out *";
        let cmd =
            SshHostConnector::detach_launch("'rupu' 'run' 'a'", "run_01X", Some(hostile)).unwrap();
        let quoted = shell_escape(hostile);
        assert!(
            cmd.contains(&format!("cd {quoted} && ")),
            "working_dir must appear as ONE shell-escaped literal: {cmd}"
        );
        // The segment between `cd ` and the launch is exactly that literal —
        // nothing of the value leaks past the closing quote.
        let after_cd = &cmd[cmd.find("cd ").unwrap() + 3..];
        let end = after_cd
            .find(" && (if command -v setsid")
            .unwrap_or_else(|| panic!("launch must follow the cd: {cmd}"));
        assert_eq!(&after_cd[..end], quoted);
        // Remove the one quoted literal; no hostile fragment may survive
        // outside it.
        let rest = cmd.replacen(&quoted, "<WD>", 1);
        for needle in ["rm -rf", "$(", "`", "\n", "\"", ">out", " *", "#"] {
            assert!(
                !rest.contains(needle),
                "{needle:?} escaped the quotes: {rest}"
            );
        }
    }

    #[test]
    fn detach_launch_refuses_unsafe_run_id() {
        for bad in [
            "",
            "run_01X; rm -rf /",
            "run_$(id)",
            "run 01X",
            "run_01X/../x",
        ] {
            let err = SshHostConnector::detach_launch("'rupu'", bad, None).unwrap_err();
            assert!(
                matches!(err, HostConnectorError::Invalid(_)),
                "{bad:?} → {err:?}"
            );
        }
        assert!(SshHostConnector::detach_launch("'rupu'", "run_01HXYZ_ok", None).is_ok());
    }

    #[test]
    fn detach_launch_captures_stderr_in_per_run_log_not_dev_null() {
        let cmd = SshHostConnector::detach_launch("'rupu' 'run' 'a'", "run_01X", None).unwrap();
        let log = "$HOME/.rupu/runs/run_01X/launch.log";
        // Both the setsid and the nohup branch append the launched process's
        // stderr to the per-run log — whichever branch the remote shell
        // actually takes.
        assert_eq!(
            cmd.matches(&format!("2>>{log} &")).count(),
            2,
            "stderr must append to the per-run log in both branches: {cmd}"
        );
        // The `2>&1` here belongs to the `command -v setsid` existence probe,
        // not the launched process's own redirect — that one must still land
        // on the per-run log, never `/dev/null` or the ssh channel's stderr.
        assert!(
            !cmd.contains("</dev/null >/dev/null 2>&1")
                && !cmd.contains("</dev/null >/dev/null 2>/dev/null"),
            "launched process's stderr must not be discarded: {cmd}"
        );
        assert!(
            cmd.starts_with("mkdir -p $HOME/.rupu/runs/run_01X && "),
            "run dir must exist before the redirect opens the log: {cmd}"
        );
        assert!(
            cmd.contains(&format!("(umask 077; : > {log}) && ")),
            "log must be created 0600 inside its own subshell: {cmd}"
        );
        // stdin/stdout exactly as before.
        assert!(cmd.contains("</dev/null >/dev/null"), "{cmd}");
        // Only the setsid-or-nohup branch is backgrounded: the outer `&)`
        // closes the subshell and the mkdir / log-create run in the ssh
        // session's foreground, so their failure is a non-zero ssh exit
        // rather than a silent "success".
        assert!(cmd.ends_with(" fi)"), "{cmd}");
        // Three lone `&` outside `&&` pairs: the `command -v setsid`
        // probe's `2>&1`, plus one backgrounding `&` per branch — only one
        // of which actually runs on the remote shell.
        let single_amps = cmd.matches('&').count() - 2 * cmd.matches("&&").count();
        assert_eq!(single_amps, 3, "probe redirect + one `&` per branch: {cmd}");
    }

    #[test]
    fn detach_fragment_falls_back_to_nohup_when_setsid_is_absent() {
        let fragment = detach_fragment("'sh' '-c' 'x'", "2>&1");
        assert_eq!(
            fragment,
            "if command -v setsid >/dev/null 2>&1; then setsid 'sh' '-c' 'x' </dev/null >/dev/null 2>&1 & else nohup 'sh' '-c' 'x' </dev/null >/dev/null 2>&1 & fi"
        );
    }

    /// End-to-end proof, not just a string assertion: run the `detach_launch`
    /// output through a REAL shell whose `PATH` has no `setsid` at all — the
    /// exact condition that broke every macOS fleet-host launch — and check
    /// the nohup-backed process actually starts and writes its output.
    #[test]
    fn detach_launch_survives_without_setsid_via_nohup() {
        fn resolve(name: &str) -> Option<std::path::PathBuf> {
            let out = std::process::Command::new("which")
                .arg(name)
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!s.is_empty()).then(|| std::path::PathBuf::from(s))
        }

        let Some(nohup) = resolve("nohup") else {
            eprintln!(
                "skipping detach_launch_survives_without_setsid_via_nohup: no nohup on this system"
            );
            return;
        };

        // A PATH containing only symlinks to the handful of tools the
        // detached launch shells out to — deliberately no `setsid`, so the
        // fallback branch is what actually executes here.
        let path_dir = tempfile::tempdir().unwrap();
        for tool in ["sh", "mkdir", "touch", "cat"] {
            let Some(real) = resolve(tool) else {
                eprintln!(
                    "skipping detach_launch_survives_without_setsid_via_nohup: no {tool} on this system"
                );
                return;
            };
            std::os::unix::fs::symlink(&real, path_dir.path().join(tool)).unwrap();
        }
        std::os::unix::fs::symlink(&nohup, path_dir.path().join("nohup")).unwrap();

        let fake_home = tempfile::tempdir().unwrap();
        let tmpfile = fake_home.path().join("started.txt");
        let remote_cmd = build_remote_command(&[
            "sh".into(),
            "-c".into(),
            format!("echo started > {}", tmpfile.display()),
        ]);
        let cmd = SshHostConnector::detach_launch(&remote_cmd, "run_01E2ENOSETSID", None).unwrap();

        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .env("HOME", fake_home.path())
            .env("PATH", path_dir.path())
            .status()
            .expect("the launcher shell itself must run");
        assert!(status.success(), "launcher shell must exit 0: {cmd}");

        // `>` creates the file empty before `echo` writes to it, so a read
        // can land in between and see `""` — only a complete line counts.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let contents = std::fs::read_to_string(&tmpfile).ok();
            if let Some(contents) = contents.as_deref().filter(|c| c.ends_with('\n')) {
                assert_eq!(contents, "started\n", "unexpected output: {contents:?}");
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!(
                    "nohup-launched process on a setsid-less PATH never wrote {} \
                     (last read: {contents:?}): {cmd}",
                    tmpfile.display()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[tokio::test]
    async fn launch_agent_dispatches_in_staged_working_dir() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let run_id = conn
            .launch_agent(crate::agent_launcher::AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                codename: None,
                agent: "reviewer".into(),
                prompt: Some("go".into()),
                mode: None,
                target: None,
                working_dir: Some(STAGED_WD.into()),
                run_id: None,
                findings_profile: None,
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: Default::default(),
            })
            .await
            .unwrap();

        let cmds = fake.commands.lock().unwrap();
        assert!(
            !cmds
                .iter()
                .any(|c| LAUNCH_GATES.iter().any(|g| c.contains(g.marker))),
            "a launch without skills sends no launch gate: {cmds:?}"
        );
        let launch = cmds
            .iter()
            .find(|c| c.contains("setsid"))
            .unwrap_or_else(|| panic!("no detached launch in {cmds:?}"));
        assert!(
            launch.contains(&format!(
                "cd '{STAGED_WD}' && (if command -v setsid >/dev/null 2>&1; then setsid 'rupu' 'run' 'reviewer'"
            )),
            "agent launch must run in the staged dir: {launch}"
        );
        assert!(
            launch.contains(&format!("2>>$HOME/.rupu/runs/{run_id}/launch.log")),
            "agent launch must keep its stderr: {launch}"
        );
    }

    #[tokio::test]
    async fn launch_agent_honours_a_coordinator_minted_run_id() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let id = conn
            .launch_agent(crate::agent_launcher::AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                codename: None,
                agent: "reviewer".into(),
                prompt: Some("go".into()),
                mode: None,
                target: None,
                working_dir: None,
                run_id: Some("run_01MINTEDBYCOORD".into()),
                findings_profile: None,
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: Default::default(),
            })
            .await
            .unwrap();
        assert_eq!(id, "run_01MINTEDBYCOORD");
        assert_eq!(
            run_store.load(&id).unwrap().worker_id.as_deref(),
            Some("host_abc")
        );
        let cmds = fake.commands.lock().unwrap();
        assert!(
            cmds.iter()
                .any(|c| c.contains("'--run-id' 'run_01MINTEDBYCOORD'")),
            "{cmds:?}"
        );
    }

    #[tokio::test]
    async fn launch_agent_passes_the_findings_profile_to_the_remote_rupu_run() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let id = conn
            .launch_agent(crate::agent_launcher::AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                agent: "sec".into(),
                prompt: Some("audit".into()),
                mode: None,
                target: None,
                working_dir: None,
                run_id: Some("run_01PROFILED".into()),
                findings_profile: Some(rupu_coverage::FindingProfile::Summary),
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: Default::default(),
                codename: None,
            })
            .await
            .unwrap();
        let cmds = fake.commands.lock().unwrap();
        let launch = cmds
            .iter()
            .find(|c| c.contains("'rupu' 'run' 'sec'"))
            .unwrap_or_else(|| panic!("no agent launch in {cmds:?}"));
        assert!(
            launch.contains("'--findings-profile' 'summary'"),
            "the remote `rupu run` must carry the profile: {launch}"
        );
        drop(cmds);
        let rec = run_store.load(&id).unwrap();
        assert_eq!(rec.worker_id.as_deref(), Some("host_abc"));
    }

    #[tokio::test]
    async fn launch_agent_passes_the_engagement_to_the_remote_rupu_run() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.launch_agent(crate::agent_launcher::AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            agent: "recon".into(),
            prompt: Some("enumerate".into()),
            mode: None,
            target: None,
            working_dir: None,
            run_id: Some("run_01ENGAGED".into()),
            findings_profile: None,
            engagement_profiles: vec!["network".into(), "web".into()],
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            codename: None,
        })
        .await
        .unwrap();
        let cmds = fake.commands.lock().unwrap();
        let launch = cmds
            .iter()
            .find(|c| c.contains("'rupu' 'run' 'recon'"))
            .unwrap_or_else(|| panic!("no agent launch in {cmds:?}"));
        assert!(
            launch.contains("'--engagement-profile' 'network' '--engagement-profile' 'web'"),
            "the remote `rupu run` must carry the engagement: {launch}"
        );
    }

    fn skilled_launch(run_id: &str) -> crate::agent_launcher::AgentLaunchRequest {
        crate::agent_launcher::AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            agent: "recon".into(),
            prompt: Some("enumerate".into()),
            mode: None,
            target: None,
            working_dir: None,
            run_id: Some(run_id.into()),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: vec!["pdf".into()],
            preload_skills: vec!["house-style".into()],
            skill_bundle: None,
            messaging: Default::default(),
            codename: None,
        }
    }

    /// The precheck command `launch_agent` sends for `req` before it creates
    /// the mirror run.
    fn precheck_of(req: &crate::agent_launcher::AgentLaunchRequest) -> String {
        let id = req.run_id.clone().unwrap();
        let argv = rupu_runtime::argv::RunArgv::Agent(req.agent_run(&id).unwrap());
        SshHostConnector::launch_gate_command(&argv).expect("a precheck gate")
    }

    fn messaging_launch(
        run_id: &str,
        messaging: LaunchMessaging,
    ) -> crate::agent_launcher::AgentLaunchRequest {
        crate::agent_launcher::AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            skills: Vec::new(),
            preload_skills: Vec::new(),
            messaging,
            ..skilled_launch(run_id)
        }
    }

    /// Each messaging switch: the capability its gate checks, the flags on
    /// the remote `rupu run`, its marker and its refusal.
    fn messaging_gates() -> [(
        LaunchMessaging,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ); 2] {
        [
            (
                LaunchMessaging::Off,
                CAP_AGENT_NO_MESSAGING,
                "'--prompt=enumerate' '--no-messaging'",
                LAUNCH_NO_MESSAGING_UNSUPPORTED,
                "host host_abc runs a rupu without --no-messaging support (no \
                 agent.no_messaging), so this unit cannot run with its messaging off; \
                 upgrade rupu there",
            ),
            (
                LaunchMessaging::Tools(vec!["msg.send".into()]),
                CAP_AGENT_MESSAGING_TOOLS,
                "'--prompt=enumerate' '--messaging-tool' 'msg.send'",
                LAUNCH_MESSAGING_TOOLS_UNSUPPORTED,
                "host host_abc runs a rupu without --messaging-tool support (no \
                 agent.messaging_tools), so this unit cannot run with only its workflow's \
                 messaging tools; upgrade rupu there",
            ),
        ]
    }

    #[tokio::test]
    async fn launch_agent_passes_messaging_to_the_remote_rupu_run_behind_the_gate() {
        for (messaging, cap, flags, _, _) in messaging_gates() {
            let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
            let (conn, _run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
            let req = || messaging_launch("run_01QUIET", messaging.clone());
            conn.launch_agent(req()).await.unwrap();
            let cmds = fake.commands.lock().unwrap();
            let gate = precheck_of(&req());
            let other = if cap == CAP_AGENT_NO_MESSAGING {
                CAP_AGENT_MESSAGING_TOOLS
            } else {
                CAP_AGENT_NO_MESSAGING
            };
            assert!(
                gate.contains(&format!("grep -qF '\"{cap}\"'"))
                    && !gate.contains(CAP_AGENT_SKILLS)
                    && !gate.contains(other),
                "{gate}"
            );
            assert_eq!(
                cmds.first(),
                Some(&gate),
                "the gate runs first, as its own command: {cmds:?}"
            );
            assert_eq!(cmds.len(), 2, "one gate command and one launch: {cmds:?}");
            let launch = &cmds[1];
            assert!(
                launch.contains(flags),
                "the remote `rupu run` must carry {flags}: {launch}"
            );
            assert!(
                launch.contains(&format!("grep -qF '\"{cap}\"'")),
                "the launch must be gated on the remote's {cap}: {launch}"
            );
        }
    }

    /// The remote's `rupu __features` lacked what the launch's messaging
    /// needs: refused before any mirror run by the gate, or, when the remote
    /// changed after the gate, by the launch's backstop with its mirror run
    /// finished failed.
    #[tokio::test]
    async fn launch_agent_refuses_a_remote_lacking_the_messaging_flags() {
        for (messaging, _, _, marker, refusal) in messaging_gates() {
            for on_launch in [false, true] {
                let exec = std::sync::Arc::new(MarkerExec {
                    marker,
                    on_launch,
                    commands: Default::default(),
                });
                let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
                let req = || messaging_launch("run_01OLDQUIET", messaging.clone());
                let err = conn.launch_agent(req()).await.unwrap_err();
                assert!(
                    matches!(&err, HostConnectorError::Unsupported(m) if m == refusal),
                    "{marker} {on_launch}: {err:?}"
                );
                if on_launch {
                    assert_eq!(exec.commands.lock().unwrap().len(), 2, "gate, then launch");
                    assert_eq!(
                        run_store.load("run_01OLDQUIET").unwrap().status,
                        rupu_orchestrator::RunStatus::Failed,
                        "no mirror run left running"
                    );
                } else {
                    assert_eq!(
                        *exec.commands.lock().unwrap(),
                        vec![precheck_of(&req())],
                        "the gate only, no launch"
                    );
                    assert!(run_store.list().unwrap().is_empty(), "no mirror run");
                }
            }
        }
    }

    #[tokio::test]
    async fn launch_agent_passes_the_skills_to_the_remote_rupu_run_behind_the_gate() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.launch_agent(skilled_launch("run_01SKILLED"))
            .await
            .unwrap();
        let cmds = fake.commands.lock().unwrap();
        assert_eq!(
            cmds.first(),
            Some(&precheck_of(&skilled_launch("run_01SKILLED"))),
            "the skills gate runs first, as its own command: {cmds:?}"
        );
        assert_eq!(
            cmds.iter()
                .filter(|c| c.contains(FEATURES_SUBCOMMAND))
                .count(),
            2,
            "one gate command and one launch, nothing more: {cmds:?}"
        );
        let launch = cmds
            .iter()
            .find(|c| c.contains("'rupu' 'run' 'recon'"))
            .unwrap_or_else(|| panic!("no agent launch in {cmds:?}"));
        assert!(
            launch.contains("'--skill' 'pdf' '--preload-skill' 'house-style'"),
            "the remote `rupu run` must carry the skills: {launch}"
        );
        assert!(
            launch.contains(&format!("grep -qF '\"{CAP_AGENT_SKILLS}\"'")),
            "the launch must be gated on the remote's agent.skills: {launch}"
        );
    }

    /// Prints `marker` on the launch (`rupu run`) when `on_launch` is set,
    /// else on every other command (the skills gate); the rest succeed empty.
    struct MarkerExec {
        marker: &'static str,
        on_launch: bool,
        commands: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl RemoteExec for MarkerExec {
        async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
            self.commands.lock().unwrap().push(remote.to_string());
            let is_launch = remote.contains("'rupu' 'run'");
            Ok(RemoteOutput {
                stdout: if is_launch == self.on_launch {
                    format!("{}\n", self.marker)
                } else {
                    String::new()
                },
                stderr: String::new(),
                success: true,
            })
        }
        fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
            panic!("no tail pump for a refused launch")
        }
        async fn run_bytes(
            &self,
            _c: &str,
            _s: Option<Vec<u8>>,
        ) -> Result<Vec<u8>, RemoteExecError> {
            unimplemented!("not used by launch_agent")
        }
    }

    const SKILLS_REFUSALS: [(&str, &str, &str); 2] = [
        (LAUNCH_SKILLS_UNSUPPORTED, "upgrade rupu", "PATH"),
        (
            LAUNCH_RUPU_NOT_FOUND,
            "rupu was not found on the remote's PATH",
            "upgrade",
        ),
    ];

    /// The remote's own `rupu __features` lacked `agent.skills`, or the
    /// remote had no `rupu` on its PATH, so the skills gate printed a marker:
    /// the unit is refused with an error that says which, before any mirror
    /// run exists or any launch is sent, and no tail pump starts.
    #[tokio::test]
    async fn launch_agent_refuses_a_remote_whose_skills_gate_printed_a_marker() {
        for (marker, says, not_says) in SKILLS_REFUSALS {
            let exec = std::sync::Arc::new(MarkerExec {
                marker,
                on_launch: false,
                commands: Default::default(),
            });
            let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
            let err = conn
                .launch_agent(skilled_launch("run_01OLDREMOTE"))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Unsupported(m)
                    if m.contains("host_abc") && m.contains(says) && !m.contains(not_says)),
                "{marker}: {err:?}"
            );
            assert_eq!(
                *exec.commands.lock().unwrap(),
                vec![precheck_of(&skilled_launch("run_01OLDREMOTE"))],
                "{marker}: the gate only, no launch"
            );
            assert!(
                run_store.list().unwrap().is_empty(),
                "{marker}: a refused launch left a mirror run"
            );
        }
    }

    /// The gate passed but the launch's own backstop printed a marker (the
    /// remote's rupu changed between the two commands): the unit is refused
    /// and its mirror run is finished failed rather than left running.
    #[tokio::test]
    async fn launch_agent_refuses_a_launch_whose_backstop_printed_a_marker() {
        for (marker, says, not_says) in SKILLS_REFUSALS {
            let exec = std::sync::Arc::new(MarkerExec {
                marker,
                on_launch: true,
                commands: Default::default(),
            });
            let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&exec));
            let err = conn
                .launch_agent(skilled_launch("run_01RACED"))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Unsupported(m)
                    if m.contains("host_abc") && m.contains(says) && !m.contains(not_says)),
                "{marker}: {err:?}"
            );
            assert_eq!(exec.commands.lock().unwrap().len(), 2, "gate, then launch");
            assert_eq!(
                run_store.load("run_01RACED").unwrap().status,
                rupu_orchestrator::RunStatus::Failed,
                "{marker}: no mirror run left running"
            );
        }
    }

    #[tokio::test]
    async fn launch_agent_rejects_a_malformed_supplied_run_id_without_dispatching() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        let err = conn
            .launch_agent(crate::agent_launcher::AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                codename: None,
                agent: "reviewer".into(),
                prompt: None,
                mode: None,
                target: None,
                working_dir: None,
                run_id: Some("../evil".into()),
                findings_profile: None,
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: Default::default(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Invalid(_)), "{err}");
        assert!(fake.commands.lock().unwrap().is_empty(), "nothing shelled");
    }

    #[tokio::test]
    async fn launch_run_dispatches_in_working_dir() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        conn.launch_run(crate::launcher::LaunchRequest {
            engagement_profiles: Vec::new(),
            file: None,
            workflow: "deploy".into(),
            inputs: Default::default(),
            mode: None,
            target: None,
            working_dir: Some(STAGED_WD.into()),
        })
        .await
        .unwrap();

        let cmds = fake.commands.lock().unwrap();
        let launch = cmds
            .iter()
            .find(|c| c.contains("setsid"))
            .unwrap_or_else(|| panic!("no detached launch in {cmds:?}"));
        assert!(
            launch.contains(&format!(
                "cd '{STAGED_WD}' && (if command -v setsid >/dev/null 2>&1; then setsid 'rupu' 'workflow' 'run' 'deploy'"
            )),
            "workflow launch must run in the working dir: {launch}"
        );
    }

    #[tokio::test]
    async fn launch_diagnostics_returns_remote_launch_log_tail() {
        let mut fake = FakeExec::ok(vec![]);
        fake.launch_log_stdout =
            Some("warning: something benign\nError: agent `reviewer` not found\n".into());
        let fake = std::sync::Arc::new(fake);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let diag = conn
            .launch_diagnostics("run_01X")
            .await
            .expect("captured stderr must surface");
        assert!(diag.contains("Error: agent `reviewer` not found"), "{diag}");
        let cmds = fake.commands.lock().unwrap();
        assert_eq!(
            cmds.as_slice(),
            ["cat $HOME/.rupu/runs/run_01X/launch.log"],
            "must read exactly the per-run log detach_launch writes"
        );
    }

    #[tokio::test]
    async fn launch_diagnostics_reads_the_log_and_is_none_when_empty() {
        // `launch_log_stdout: None` → the fake answers an empty stdout: a
        // healthy launch that wrote nothing to stderr.
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        assert_eq!(conn.launch_diagnostics("run_01X").await, None);
        // Silence must mean "looked and found nothing", not "didn't look".
        assert!(
            fake.commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "cat $HOME/.rupu/runs/run_01X/launch.log"),
            "the log must actually be read"
        );
    }

    #[tokio::test]
    async fn launch_diagnostics_refuses_unsafe_run_id_without_shelling_out() {
        let mut fake = FakeExec::ok(vec![]);
        fake.launch_log_stdout = Some("would leak".into());
        let fake = std::sync::Arc::new(fake);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        for bad in ["run_01X; rm -rf /", "run_$(id)", "../etc/passwd", ""] {
            assert_eq!(conn.launch_diagnostics(bad).await, None, "{bad:?}");
        }
        assert!(
            fake.commands.lock().unwrap().is_empty(),
            "an id outside [A-Za-z0-9_] must never reach the host: {:?}",
            fake.commands.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn launch_diagnostics_bounds_excerpt_to_the_tail() {
        let mut fake = FakeExec::ok(vec![]);
        fake.launch_log_stdout = Some(format!(
            "{}\nError: the actual reason",
            "x".repeat(LAUNCH_DIAGNOSTICS_MAX_CHARS * 2)
        ));
        let fake = std::sync::Arc::new(fake);
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let diag = conn.launch_diagnostics("run_01X").await.unwrap();
        assert!(
            diag.chars().count() <= LAUNCH_DIAGNOSTICS_MAX_CHARS + 1,
            "excerpt must be bounded (got {} chars)",
            diag.chars().count()
        );
        assert!(
            diag.starts_with('…'),
            "truncation must be marked: {diag:.20}"
        );
        assert!(
            diag.ends_with("Error: the actual reason"),
            "the TAIL carries the diagnosis and must survive"
        );
    }

    #[test]
    fn tail_chars_keeps_the_tail_on_char_boundaries() {
        assert_eq!(tail_chars("abc", 5), "abc");
        assert_eq!(tail_chars("abc", 3), "abc");
        assert_eq!(tail_chars("abcdef", 3), "…def");
        assert_eq!(tail_chars("ééé", 2), "…éé");
    }

    // ── Workspace sync (stage/collect/discard) tests ─────────────────────────

    #[tokio::test]
    async fn ssh_stage_rejects_multiline_working_dir() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(
            b"/cache/workspace-sync/x/work\nrm -rf /\n".to_vec(),
        ));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn.stage_workspace(b"PAYLOAD".to_vec()).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Invalid(_)), "{err:?}");
    }

    #[tokio::test]
    async fn ssh_stage_rejects_relative_working_dir() {
        let fake =
            std::sync::Arc::new(FakeExec::with_bytes_ok(b"workspace-sync/x/work\n".to_vec()));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn.stage_workspace(b"PAYLOAD".to_vec()).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Invalid(_)), "{err:?}");
    }

    #[tokio::test]
    async fn ssh_stage_returns_working_dir_line() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(
            b"/cache/workspace-sync/x/work\n".to_vec(),
        ));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let dir = conn.stage_workspace(b"PAYLOAD".to_vec()).await.unwrap();
        assert_eq!(dir, "/cache/workspace-sync/x/work");

        let (cmd, stdin) = fake.last_bytes_call.lock().unwrap().clone().unwrap();
        assert!(cmd.contains("__workspace") && cmd.contains("stage"));
        assert_eq!(stdin.as_deref(), Some(&b"PAYLOAD"[..]));
    }

    #[tokio::test]
    async fn ssh_stage_nonzero_maps_to_remote_error() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_err(RemoteExecError::NonZero {
            code: Some(1),
            stderr: "helper failed".into(),
        }));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn.stage_workspace(b"x".to_vec()).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Remote(1, _)), "{err:?}");
    }

    #[tokio::test]
    async fn ssh_stage_spawn_failure_maps_to_unreachable() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_err(RemoteExecError::Spawn(
            "no route".into(),
        )));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn.stage_workspace(b"x".to_vec()).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Unreachable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn ssh_stage_oversize_payload_rejected() {
        // No run_bytes call is expected to reach the exec — the size guard
        // must reject before spawning ssh — but script an Ok anyway so a
        // regression that skips the guard fails loudly on the assertion
        // below rather than panicking on an un-scripted FakeExec.
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(Vec::new()));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let huge = vec![0u8; MAX_WORKSPACE_BYTES + 1];
        let err = conn.stage_workspace(huge).await.unwrap_err();
        assert!(matches!(err, HostConnectorError::Invalid(_)), "{err:?}");
        assert!(
            fake.last_bytes_call.lock().unwrap().is_none(),
            "oversize payload must be rejected before touching run_bytes"
        );
    }

    #[tokio::test]
    async fn ssh_collect_returns_delta_bytes() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(b"DELTA-BYTES".to_vec()));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let bytes = conn
            .collect_workspace_delta("/cache/workspace-sync/x/work")
            .await
            .unwrap();
        assert_eq!(bytes, b"DELTA-BYTES");

        let (cmd, stdin) = fake.last_bytes_call.lock().unwrap().clone().unwrap();
        assert!(cmd.contains("__workspace") && cmd.contains("collect"));
        assert!(stdin.is_none());
    }

    #[tokio::test]
    async fn ssh_collect_oversize_rejected() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(vec![0u8; MAX_WORKSPACE_BYTES + 1]));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        let err = conn
            .collect_workspace_delta("/cache/workspace-sync/x/work")
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Invalid(_)), "{err:?}");
    }

    #[tokio::test]
    async fn ssh_discard_issues_remote_discard_command() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_ok(Vec::new()));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        conn.discard_workspace("/cache/workspace-sync/x/work")
            .await
            .unwrap();

        let (cmd, stdin) = fake.last_bytes_call.lock().unwrap().clone().unwrap();
        assert!(cmd.contains("__workspace") && cmd.contains("discard"));
        assert!(stdin.is_none());
    }

    #[tokio::test]
    async fn ssh_discard_maps_remote_failure() {
        let fake = std::sync::Arc::new(FakeExec::with_bytes_err(RemoteExecError::NonZero {
            code: Some(3),
            stderr: "already gone".into(),
        }));
        let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

        // discard_workspace itself still surfaces a mapped error — the
        // dispatcher (not this connector) is what treats it as best-effort by
        // ignoring the `Result`.
        let err = conn
            .discard_workspace("/cache/workspace-sync/x/work")
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Remote(3, _)), "{err:?}");
    }

    // ── Task 6: run.json-while-alive, live active step, terminal batch pull ──

    fn agent_spec() -> crate::node::protocol::RunSpec {
        crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Agent,
            name: "reviewer".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        }
    }

    fn workflow_spec() -> crate::node::protocol::RunSpec {
        crate::node::protocol::RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: crate::node::protocol::RunSpecKind::Workflow,
            name: "wf".into(),
            inputs: std::collections::BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        }
    }

    #[tokio::test]
    async fn note_transcript_started_sets_the_live_active_step_and_finish_clears_it() {
        let fake = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.mirror
            .create_run("run_01LIVE", "host_abc", &agent_spec())
            .await
            .unwrap();

        conn.mirror
            .note_transcript_started("run_01LIVE", "host_abc")
            .await
            .unwrap();
        let rec = run_store.load("run_01LIVE").unwrap();
        assert_eq!(rec.active_step_id.as_deref(), Some("agent"));
        assert_eq!(
            rec.active_step_transcript_path,
            Some(conn.mirror.transcript_mirror_path("run_01LIVE"))
        );
        assert!(matches!(
            conn.mirror
                .note_transcript_started("run_01LIVE", "host_other")
                .await,
            Err(crate::node::MirrorError::WrongNode(_))
        ));

        conn.mirror
            .finish("run_01LIVE", "host_abc", "completed")
            .await
            .unwrap();
        let rec = run_store.load("run_01LIVE").unwrap();
        assert_eq!(rec.active_step_id, None);
        assert_eq!(rec.active_step_transcript_path, None);
    }

    /// The ledger pull expands `$HOME` remotely (unquoted run dir, quoted
    /// `"…/$f"`) and frames each file the way `split_batched_cat` reads.
    #[test]
    fn ledger_pull_command_frames_every_ledger_under_the_remote_run_dir() {
        let cmd = ledger_pull_command("run_01LEDGER");
        assert_eq!(
            cmd,
            "for f in usage.jsonl coverage.jsonl netflow.jsonl; do printf '==> %s <==\\n' \"$f\"; \
             cat \"$HOME/.rupu/runs/run_01LEDGER/$f\" 2>/dev/null; \
             printf '\\n==> end %s <==\\n' \"$?\"; done"
        );
        let framed = "==> usage.jsonl <==\n{\"u\":1}\n\n==> end 0 <==\n\
                      ==> coverage.jsonl <==\n\n==> end 0 <==\n\
                      ==> netflow.jsonl <==\n{\"kind\":\"begin\"}\n\n==> end 0 <==\n";
        let sections = split_ledger_pull(framed);
        assert_eq!(
            sections.get(LEDGER_USAGE).map(String::as_str),
            Some("{\"u\":1}\n")
        );
        assert_eq!(sections.get(LEDGER_COVERAGE).map(String::as_str), Some(""));
        assert_eq!(
            sections.get(LEDGER_NETFLOW).map(String::as_str),
            Some("{\"kind\":\"begin\"}\n")
        );
    }

    /// A section counts only when its trailer carries `cat`'s exit status 0:
    /// a read that failed mid-file (nonzero), a trailer without a status, or
    /// a section cut off before its trailer all read as "did not arrive".
    #[test]
    fn split_ledger_pull_drops_a_section_whose_cat_did_not_exit_zero() {
        let framed = "==> usage.jsonl <==\n{\"u\":1}\n\n==> end 1 <==\n\
                      ==> coverage.jsonl <==\n{\"c\":1}\n\n==> end <==\n";
        assert!(split_ledger_pull(framed).is_empty());
        let cut = "==> usage.jsonl <==\n{\"u\":1}\n";
        assert!(split_ledger_pull(cut).is_empty());
    }

    #[test]
    fn batch_cat_command_quotes_each_path_and_brackets_each_file() {
        let cmd = batch_cat_command(&["/a/run_01A.jsonl".into(), "/b/it's.jsonl".into()]);
        assert_eq!(
            cmd,
            "for p in '/a/run_01A.jsonl' '/b/it'\\''s.jsonl'; do printf '==> %s <==\\n' \"$p\"; cat \"$p\" 2>/dev/null; printf '\\n==> end <==\\n'; done"
        );
    }

    #[test]
    fn split_batched_cat_separates_files_and_drops_the_synthetic_trailing_newline() {
        let stdout = "==> /a/one.jsonl <==\n{\"a\":1}\n{\"a\":2}\n\n==> end <==\n\
                      ==> /a/absent.jsonl <==\n\n==> end <==\n\
                      ==> /a/torn.jsonl <==\n{\"t\":1}\n{\"t\":\n==> end <==\n";
        let files = split_batched_cat(stdout);
        assert_eq!(files["/a/one.jsonl"], "{\"a\":1}\n{\"a\":2}\n");
        assert_eq!(files["/a/absent.jsonl"], "");
        assert_eq!(
            files["/a/torn.jsonl"], "{\"t\":1}\n{\"t\":\n",
            "a torn last line is kept"
        );
        assert_eq!(files.len(), 3);
        // A stream cut mid-file never yields that file at all.
        let cut = "==> /a/one.jsonl <==\n{\"a\":1}\n";
        assert!(split_batched_cat(cut).is_empty());
    }

    /// Build the remote's `run.json` body from a REAL `RunRecord` so the
    /// mirror's `RunJson` parse cannot silently fail on a hand-written shape.
    fn remote_run_json(
        run_store: &rupu_orchestrator::RunStore,
        run_id: &str,
        status: rupu_orchestrator::RunStatus,
        active: Option<(&str, &str)>,
    ) -> String {
        let mut rec = run_store.load(run_id).unwrap();
        rec.status = status;
        rec.worker_id = None; // the remote does not know it is a mirror
        rec.active_step_id = active.map(|(id, _)| id.to_string());
        rec.active_step_transcript_path = active.map(|(_, p)| std::path::PathBuf::from(p));
        serde_json::to_string(&rec).unwrap()
    }

    #[tokio::test]
    async fn tail_pump_mirrors_run_json_while_the_run_is_still_alive() {
        let run_id = "run_01ALIVE";
        // Two-phase construction: the mirror record must exist before the
        // remote run.json body can be derived from it.
        let fake_probe = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn0, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake_probe));
        conn0
            .mirror
            .create_run(run_id, &conn0.host_id, &workflow_spec())
            .await
            .unwrap();
        let alive_json = remote_run_json(
            &run_store,
            run_id,
            rupu_orchestrator::RunStatus::Running,
            Some(("build", "/remote/proj/.rupu/transcripts/run_01BUILD.jsonl")),
        );
        let fake = std::sync::Arc::new(FakeExec::with_cat_stdout(vec![], alive_json));
        let mirror = std::sync::Arc::clone(&conn0.mirror);
        let exec: std::sync::Arc<dyn RemoteExec> = fake;
        let conn =
            SshHostConnector::new("host_abc", exec, mirror, std::sync::Arc::clone(&run_store));
        conn.spawn_tail_pump(run_id.to_string());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.active_step_id.as_deref() == Some("build") {
                assert_eq!(
                    rec.active_step_transcript_path,
                    Some(std::path::PathBuf::from(
                        "/remote/proj/.rupu/transcripts/run_01BUILD.jsonl"
                    ))
                );
                assert_eq!(rec.status, rupu_orchestrator::RunStatus::Running);
                assert_eq!(
                    rec.worker_id.as_deref(),
                    Some("host_abc"),
                    "identity re-pinned"
                );
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("non-terminal run.json was never mirrored");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn tail_pump_first_transcript_header_marks_the_agent_step_live() {
        let run_id = "run_01LIVEHDR";
        let tail_lines = vec![
            format!("==> /home/ci/.rupu/transcripts/{run_id}.jsonl <=="),
            r#"{"type":"run_start","agent":"reviewer"}"#.to_string(),
        ];
        // No run.json yet (an agent run writes it only at the end) → the
        // interval probe answers Absent and the pump stays open.
        let fake = std::sync::Arc::new(FakeExec::ok(tail_lines));
        let (conn, run_store, _tmp) = make_conn(std::sync::Arc::clone(&fake));
        conn.mirror
            .create_run(run_id, &conn.host_id, &agent_spec())
            .await
            .unwrap();
        conn.spawn_tail_pump(run_id.to_string());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.active_step_id.as_deref() == Some("agent") {
                assert_eq!(
                    rec.active_step_transcript_path,
                    Some(conn.mirror.transcript_mirror_path(run_id))
                );
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("active step never set from the transcript header");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn tail_pump_terminal_pulls_every_recorded_step_transcript_into_the_cache() {
        let run_id = "run_01PULLALL";
        let step_a = "/home/ci/proj/.rupu/transcripts/run_01STEPA.jsonl";
        let step_b = "/home/ci/proj/.rupu/transcripts/run_01STEPB.jsonl";
        // The terminal probe can run before a tailed line arrives (one still
        // in flight from the host is not ready). Pre-seed the LOCAL mirror with
        // the artifacts the tail would have delivered (that is what
        // `recorded_transcript_paths` reads), and feed no tail lines.
        let fake_probe = std::sync::Arc::new(FakeExec::ok(vec![]));
        let (conn0, run_store, tmp) = make_conn(std::sync::Arc::clone(&fake_probe));
        conn0
            .mirror
            .create_run(run_id, &conn0.host_id, &workflow_spec())
            .await
            .unwrap();
        conn0
            .mirror
            .append(
                run_id,
                "host_abc",
                ArtifactFile::StepResults,
                &format!(r#"{{"step_id":"a","run_id":"run_01STEPA","transcript_path":"{step_a}","output":"","success":true,"skipped":false,"rendered_prompt":"","finished_at":"2026-09-04T00:00:00Z"}}"#),
            )
            .await.unwrap();
        conn0
            .mirror
            .append(
                run_id,
                "host_abc",
                ArtifactFile::Events,
                &format!(r#"{{"type":"step_working","run_id":"{run_id}","step_id":"b","transcript_path":"{step_b}"}}"#),
            )
            .await.unwrap();
        let run_json = remote_run_json(
            &run_store,
            run_id,
            rupu_orchestrator::RunStatus::Completed,
            None,
        );
        let mut fake = FakeExec::with_cat_stdout(vec![], run_json);
        fake.batch_cat_stdout = Some(format!(
            "==> {step_a} <==\n{{\"type\":\"run_start\"}}\n\n==> end <==\n==> {step_b} <==\n\n==> end <==\n"
        ));
        let fake = std::sync::Arc::new(fake);
        let mirror = std::sync::Arc::clone(&conn0.mirror);
        let exec: std::sync::Arc<dyn RemoteExec> = std::sync::Arc::clone(&fake) as _;
        let conn =
            SshHostConnector::new("host_abc", exec, mirror, std::sync::Arc::clone(&run_store));
        conn.spawn_tail_pump(run_id.to_string());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if run_store.load(run_id).unwrap().status != rupu_orchestrator::RunStatus::Running {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("pump never finalized");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // Join the pump's terminal work the way the dispatcher does.
        conn.await_run_mirror(run_id).await;

        let cache_a = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01STEPA.jsonl");
        let cache_b = tmp
            .path()
            .join("mirror/host_abc/transcripts/run_01STEPB.jsonl");
        assert_eq!(
            std::fs::read_to_string(&cache_a).unwrap(),
            "{\"type\":\"run_start\"}\n"
        );
        assert!(crate::host::transcript_paths::is_complete(&cache_a));
        assert_eq!(
            std::fs::read_to_string(&cache_b).unwrap(),
            "",
            "absent remote file → empty complete answer"
        );
        assert!(crate::host::transcript_paths::is_complete(&cache_b));

        let cmds = fake.commands.lock().unwrap();
        let batch: Vec<_> = cmds.iter().filter(|c| c.starts_with("for p in ")).collect();
        assert_eq!(
            batch.len(),
            1,
            "exactly one ssh invocation for all files: {cmds:?}"
        );
        assert!(
            batch[0].contains(&format!("'{step_a}'")) && batch[0].contains(&format!("'{step_b}'"))
        );
    }

    // ── End-to-end SSH workspace-sync parity (ssh-ws T5) ─────────────────────
    //
    // `RemoteExec` and `SshHostConnector` are `pub(crate)`, so this e2e cannot
    // live in `crates/rupu-cp/tests/` as an integration test — it is a unit
    // test here instead, mirroring where the existing `FakeExec` SSH tests
    // live. `HelperExec` is a `RemoteExec` double that, unlike `FakeExec`
    // above (which returns scripted bytes), actually calls the *real* shared
    // staging core (`workspace_stage::stage_to_dir` / `collect_from_dir`)
    // against a tempdir standing in for the remote cache root. This proves
    // the SSH connector's command-building + byte-piping wiring end-to-end
    // against the same core the Local/HttpCp transports use (3c's
    // `workspace_sync_e2e.rs`), for both a git and a non-git (tar) workspace.
    mod e2e_workspace_sync {
        use super::*;
        use crate::host::workspace_stage::{collect_from_dir, stage_to_dir};

        /// A `RemoteExec` double that dispatches on the remote command string
        /// and runs the *real* shared staging core against `self.cache`
        /// (standing in for the remote host's cache root). Stateful — unlike
        /// `FakeExec`'s single-shot scripted `run_bytes`, this must serve both
        /// a stage call and a collect call for the same test.
        struct HelperExec {
            cache: tempfile::TempDir,
        }

        impl HelperExec {
            fn new() -> Self {
                Self {
                    cache: tempfile::tempdir().unwrap(),
                }
            }
        }

        /// Extract the last single-quoted token from a `build_remote_command`
        /// output, e.g. `'rupu' '__workspace' 'collect' '/cache/.../work'` ->
        /// `/cache/.../work`. Good enough for test-generated paths, which
        /// never contain an embedded `'`.
        fn last_quoted_arg(cmd: &str) -> String {
            let trimmed = cmd.trim_end();
            let body = trimmed
                .strip_suffix('\'')
                .expect("remote command must end with a quoted arg");
            let start = body.rfind('\'').expect("expected an opening quote") + 1;
            body[start..].to_string()
        }

        #[async_trait::async_trait]
        impl RemoteExec for HelperExec {
            async fn run(&self, _remote_command: &str) -> Result<RemoteOutput, RemoteExecError> {
                unimplemented!("HelperExec only exercises run_bytes for workspace sync")
            }

            fn spawn_lines(&self, _remote_command: &str) -> Result<LineStream, RemoteExecError> {
                unimplemented!("HelperExec only exercises run_bytes for workspace sync")
            }

            async fn run_bytes(
                &self,
                remote_command: &str,
                stdin: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                if remote_command.contains("__workspace") && remote_command.contains("stage") {
                    let payload = stdin.unwrap_or_default();
                    let dir = stage_to_dir(&payload, self.cache.path()).map_err(|e| {
                        RemoteExecError::NonZero {
                            code: Some(1),
                            stderr: e.to_string(),
                        }
                    })?;
                    let mut out = dir.into_bytes();
                    out.push(b'\n');
                    Ok(out)
                } else if remote_command.contains("__workspace")
                    && remote_command.contains("collect")
                {
                    let dir = last_quoted_arg(remote_command);
                    collect_from_dir(&dir, self.cache.path()).map_err(|e| {
                        RemoteExecError::NonZero {
                            code: Some(1),
                            stderr: e.to_string(),
                        }
                    })
                } else {
                    panic!("HelperExec: unexpected remote command: {remote_command}");
                }
            }
        }

        /// Build a coordinator workspace: a plain non-git dir when `use_git`
        /// is `false`, or a minimal git repo with one committed file when
        /// `true` — mirrors `workspace_stage::tests::git_init`.
        fn build_workspace(dir: &std::path::Path, use_git: bool) {
            std::fs::write(dir.join("a.txt"), "orig").unwrap();
            if use_git {
                let repo = git2::Repository::init(dir).unwrap();
                let mut cfg = repo.config().unwrap();
                cfg.set_str("user.name", "t").unwrap();
                cfg.set_str("user.email", "t@e").unwrap();
                let mut idx = repo.index().unwrap();
                idx.add_path(std::path::Path::new("a.txt")).unwrap();
                idx.write().unwrap();
                let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
                let sig = repo.signature().unwrap();
                repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                    .unwrap();
            }
        }

        #[tokio::test]
        async fn ssh_workspace_sync_round_trips_git_and_tar() {
            for use_git in [true, false] {
                // 1. Build the coordinator workspace and pack it.
                let coordinator = tempfile::tempdir().unwrap();
                build_workspace(coordinator.path(), use_git);
                let payload = rupu_workspace::pack(coordinator.path()).unwrap();
                assert_eq!(
                    payload.mode,
                    if use_git {
                        rupu_workspace::SyncMode::Git
                    } else {
                        rupu_workspace::SyncMode::Tar
                    },
                    "use_git={use_git}"
                );
                let encoded = crate::host::connector::encode_payload(&payload);

                // 2. SshHostConnector wired to a HelperExec backed by a fresh
                // tempdir cache root standing in for the remote host.
                let fake = std::sync::Arc::new(HelperExec::new());
                let (conn, _store, _tmp) = make_conn(std::sync::Arc::clone(&fake));

                // 3. Stage: connector pipes the encoded payload over
                // `run_bytes`, HelperExec runs the real `stage_to_dir`.
                let dir = conn.stage_workspace(encoded).await.unwrap_or_else(|e| {
                    panic!("stage_workspace failed (use_git={use_git}): {e:?}")
                });

                // 4. Simulate the remote agent editing a file under `dir`.
                std::fs::write(std::path::Path::new(&dir).join("a.txt"), "EDITED").unwrap();

                // 5. Collect: connector issues the collect command, HelperExec
                // runs the real `collect_from_dir`, returns the encoded delta.
                let delta_bytes = conn
                    .collect_workspace_delta(&dir)
                    .await
                    .unwrap_or_else(|e| {
                        panic!("collect_workspace_delta failed (use_git={use_git}): {e:?}")
                    });
                let delta = crate::host::connector::decode_delta(&delta_bytes).unwrap();
                assert!(
                    delta.changed.iter().any(|p| p == "a.txt"),
                    "use_git={use_git}: expected a.txt in changed set, got {:?}",
                    delta.changed
                );

                // 6. Apply the delta to a FRESH copy of the coordinator
                // workspace (not the one that was packed) and assert the
                // edit landed — proving parity with the Local/HttpCp path
                // over the SSH command/pipe wiring.
                let fresh = tempfile::tempdir().unwrap();
                build_workspace(fresh.path(), use_git);
                rupu_workspace::apply_deltas(fresh.path(), std::slice::from_ref(&delta)).unwrap();
                let applied = std::fs::read_to_string(fresh.path().join("a.txt")).unwrap();
                assert_eq!(
                    applied, "EDITED",
                    "use_git={use_git}: edit must land on the fresh coordinator copy"
                );

                // Scratch dir is cleaned up by collect_from_dir.
                assert!(!std::path::Path::new(&dir).exists());
            }
        }
    }

    // ── Shipping a placed unit's skills ───────────────────────────────────────

    mod ship_skills {
        use super::*;
        use crate::host::skill_ship::{ShipOutcome, SkillBundle};
        use rupu_skills::ship::{decode_stream, MAX_BUNDLE_BYTES};

        /// Scripted remote for `ship_skills`: `run` (the gate + `missing`
        /// command) prints `missing_stdout`; `run_bytes` (`receive`) acks
        /// every skill it decodes, or all but the last with `drop_ack`.
        struct ShipExec {
            missing_stdout: String,
            drop_ack: bool,
            runs: std::sync::Mutex<Vec<String>>,
            receives: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
        }

        impl ShipExec {
            fn new(missing_stdout: impl Into<String>) -> Arc<Self> {
                Arc::new(Self {
                    missing_stdout: missing_stdout.into(),
                    drop_ack: false,
                    runs: Default::default(),
                    receives: Default::default(),
                })
            }
        }

        #[async_trait::async_trait]
        impl RemoteExec for ShipExec {
            async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
                self.runs.lock().unwrap().push(remote.to_string());
                let launch = remote.contains("'rupu' 'run'");
                Ok(RemoteOutput {
                    stdout: if launch {
                        String::new()
                    } else {
                        self.missing_stdout.clone()
                    },
                    stderr: String::new(),
                    success: true,
                })
            }
            fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
                Ok(Box::pin(futures_util::stream::pending()))
            }
            async fn run_bytes(
                &self,
                cmd: &str,
                stdin: Option<Vec<u8>>,
            ) -> Result<Vec<u8>, RemoteExecError> {
                let stdin = stdin.unwrap_or_default();
                self.receives
                    .lock()
                    .unwrap()
                    .push((cmd.to_string(), stdin.clone()));
                let mut got = decode_stream(&mut &stdin[..], MAX_BUNDLE_BYTES).unwrap();
                if self.drop_ack {
                    got.pop();
                }
                Ok(got
                    .iter()
                    .map(|(r, _)| format!("ok {}\n", r.content_hash))
                    .collect::<String>()
                    .into_bytes())
            }
        }

        fn bundle(dir: &Path, names: &[&str]) -> SkillBundle {
            SkillBundle::new(
                names
                    .iter()
                    .map(|n| {
                        let root = dir.join(n);
                        std::fs::create_dir_all(&root).unwrap();
                        std::fs::write(
                            root.join("SKILL.md"),
                            format!("---\nname: {n}\ndescription: {n} skill.\n---\n\nDo {n}.\n"),
                        )
                        .unwrap();
                        Arc::new(
                            rupu_skills::load_skill(&root, rupu_skills::Layer::Global).unwrap(),
                        )
                    })
                    .collect(),
            )
        }

        fn ref_arg(b: &SkillBundle, i: usize) -> String {
            let p = &b.pack().unwrap()[i];
            format!("{}:{}:{}", p.hash.hex(), p.layer, p.name)
        }

        #[tokio::test]
        async fn a_remote_without_the_feature_is_a_downgrade_naming_the_host() {
            let tmp = tempfile::tempdir().unwrap();
            let exec = ShipExec::new(format!("{SKILLS_BUNDLE_UNSUPPORTED}\n"));
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            let out = conn
                .ship_skills(&bundle(tmp.path(), &["pdf"]))
                .await
                .unwrap();
            assert!(
                matches!(&out, ShipOutcome::Unsupported(m)
                    if m.contains("host_abc") && m.contains("agent.skill_bundle")
                        && !m.contains("installed skills")),
                "{out:?}"
            );
            assert!(exec.receives.lock().unwrap().is_empty());
            let runs = exec.runs.lock().unwrap();
            assert_eq!(runs.len(), 1, "{runs:?}");
            assert!(
                runs[0].contains(&format!("grep -qF '\"{CAP_AGENT_SKILL_BUNDLE}\"'"))
                    && runs[0].contains("'rupu' '__skills' 'missing'"),
                "the missing query runs behind the feature gate: {}",
                runs[0]
            );
        }

        /// An old host is asked once per connector: a fan-out of units to it,
        /// concurrent or later, runs the gate command exactly once, so it
        /// never bursts ssh connections at the host.
        #[tokio::test]
        async fn a_downgrade_is_asked_once_per_host() {
            let tmp = tempfile::tempdir().unwrap();
            let exec = ShipExec::new(format!("{SKILLS_BUNDLE_UNSUPPORTED}\n"));
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            let conn = Arc::new(conn);
            let b = bundle(tmp.path(), &["pdf"]);
            let tasks: Vec<_> = (0..20)
                .map(|_| {
                    let (conn, b) = (Arc::clone(&conn), b.clone());
                    tokio::spawn(async move { conn.ship_skills(&b).await })
                })
                .collect();
            for t in tasks {
                let out = t.await.unwrap().unwrap();
                assert!(matches!(out, ShipOutcome::Unsupported(_)), "{out:?}");
            }
            let out = conn.ship_skills(&b).await.unwrap();
            assert!(matches!(out, ShipOutcome::Unsupported(m) if m.contains("host_abc")));
            assert_eq!(exec.runs.lock().unwrap().len(), 1, "the gate ran once");
            assert!(exec.receives.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_remote_without_rupu_is_an_error() {
            let tmp = tempfile::tempdir().unwrap();
            let exec = ShipExec::new(format!("{LAUNCH_RUPU_NOT_FOUND}\n"));
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            let err = conn
                .ship_skills(&bundle(tmp.path(), &["pdf"]))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Unsupported(m)
                    if m.contains("host_abc") && m.contains("PATH")),
                "{err:?}"
            );
        }

        #[tokio::test]
        async fn ships_only_what_the_host_lacks_and_lists_every_skill() {
            let tmp = tempfile::tempdir().unwrap();
            let b = bundle(tmp.path(), &["pdf", "sql"]);
            let lacking = ref_arg(&b, 1);
            let exec = ShipExec::new(format!("{lacking}\n"));
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));

            let out = conn.ship_skills(&b).await.unwrap();
            let packed = b.pack().unwrap();
            assert_eq!(
                out,
                ShipOutcome::Shipped(crate::host::skill_ship::manifest_of(&packed))
            );
            let ShipOutcome::Shipped(m) = &out else {
                unreachable!()
            };
            assert_eq!(m.skills.len(), 2, "the host's own copy is listed too");
            {
                let runs = exec.runs.lock().unwrap();
                assert_eq!(runs.len(), 1);
                assert!(runs[0].contains(&ref_arg(&b, 0)) && runs[0].contains(&lacking));
                let receives = exec.receives.lock().unwrap();
                assert_eq!(receives.len(), 1);
                let (cmd, stdin) = &receives[0];
                assert!(cmd.contains("'rupu' '__skills' 'receive'"), "{cmd}");
                let sent = decode_stream(&mut &stdin[..], MAX_BUNDLE_BYTES).unwrap();
                assert_eq!(sent.len(), 1);
                assert_eq!(sent[0].0, packed[1].reference());
                assert_eq!(sent[0].1, packed[1].bytes);
            }

            // Confirmed: a second ship of the same bundle asks nothing.
            assert_eq!(conn.ship_skills(&b).await.unwrap(), out);
            assert_eq!(exec.runs.lock().unwrap().len(), 1);
            assert_eq!(exec.receives.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_host_lacking_nothing_gets_no_receive() {
            let tmp = tempfile::tempdir().unwrap();
            let exec = ShipExec::new("");
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            let out = conn
                .ship_skills(&bundle(tmp.path(), &["pdf"]))
                .await
                .unwrap();
            assert!(matches!(out, ShipOutcome::Shipped(_)), "{out:?}");
            assert!(exec.receives.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_receive_missing_an_ack_is_an_error_and_confirms_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let b = bundle(tmp.path(), &["pdf"]);
            let exec = Arc::new(ShipExec {
                missing_stdout: format!("{}\n", ref_arg(&b, 0)),
                drop_ack: true,
                runs: Default::default(),
                receives: Default::default(),
            });
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            let err = conn.ship_skills(&b).await.unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Remote(_, m)
                    if m.contains("host_abc") && m.contains("pdf")),
                "{err:?}"
            );
            let _ = conn.ship_skills(&b).await;
            assert_eq!(exec.receives.lock().unwrap().len(), 2, "retried");
        }

        #[tokio::test]
        async fn a_missing_line_the_coordinator_never_sent_is_an_error() {
            let tmp = tempfile::tempdir().unwrap();
            let exec = ShipExec::new(format!("{}:global:other\n", "0".repeat(64)));
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            let err = conn
                .ship_skills(&bundle(tmp.path(), &["pdf"]))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Remote(_, m) if m.contains("host_abc")),
                "{err:?}"
            );
            assert!(exec.receives.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn an_empty_bundle_needs_nothing() {
            let exec = ShipExec::new("");
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            assert_eq!(
                conn.ship_skills(&SkillBundle::default()).await.unwrap(),
                ShipOutcome::NotNeeded
            );
            assert!(exec.runs.lock().unwrap().is_empty());
        }

        /// The manifest rides the launch: `agent_run()` renders it and
        /// `to_shell` puts it on the remote `rupu run`.
        #[tokio::test]
        async fn launch_agent_carries_the_skill_bundle() {
            let exec = ShipExec::new("");
            let (conn, _store, _t) = make_conn(Arc::clone(&exec));
            let mut req = skilled_launch("run_01BUNDLE");
            req.skills.clear();
            req.preload_skills.clear();
            req.skill_bundle = Some(rupu_skills::ship::SkillBundleManifest {
                version: 1,
                skills: vec![rupu_skills::ship::ShippedSkillRef {
                    layer: rupu_skills::Layer::Global,
                    name: "pdf".into(),
                    content_hash: "a".repeat(64),
                }],
            });
            conn.launch_agent(req).await.unwrap();
            let runs = exec.runs.lock().unwrap();
            let launch = runs
                .iter()
                .find(|c| c.contains("'rupu' 'run' 'recon'"))
                .unwrap_or_else(|| panic!("no agent launch in {runs:?}"));
            assert!(launch.contains("'--skill-bundle={"), "{launch}");
            assert!(launch.contains(&"a".repeat(64)), "{launch}");
            assert!(
                launch.contains(&format!("grep -qF '\"{CAP_AGENT_SKILL_BUNDLE}\"'"))
                    && launch.contains(SKILLS_BUNDLE_UNSUPPORTED),
                "the launch is gated on the remote's agent.skill_bundle: {launch}"
            );
            assert_eq!(runs.len(), 1, "no separate pre-launch command: {runs:?}");
        }

        /// A launch carrying a bundle to a remote whose rupu can't take it (a
        /// direct API launch, or a host rolled back after it confirmed the
        /// skills): the launch's own gate prints the marker, and the unit is
        /// refused naming the host, its mirror run finished failed.
        #[tokio::test]
        async fn launch_agent_refuses_a_bundle_the_remote_gate_refused() {
            let exec = Arc::new(MarkerExec {
                marker: SKILLS_BUNDLE_UNSUPPORTED,
                on_launch: true,
                commands: Default::default(),
            });
            let (conn, run_store, _t) = make_conn(Arc::clone(&exec));
            let mut req = skilled_launch("run_01OLDBUNDLE");
            req.skills.clear();
            req.preload_skills.clear();
            req.skill_bundle = Some(rupu_skills::ship::SkillBundleManifest {
                version: 1,
                skills: Vec::new(),
            });
            let err = conn.launch_agent(req).await.unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Unsupported(m)
                    if m.contains("host_abc") && m.contains(CAP_AGENT_SKILL_BUNDLE)),
                "{err:?}"
            );
            assert_eq!(exec.commands.lock().unwrap().len(), 1, "the launch only");
            assert_eq!(
                run_store.load("run_01OLDBUNDLE").unwrap().status,
                rupu_orchestrator::RunStatus::Failed,
                "no mirror run left running"
            );
        }
    }

    // ── Operator messages (spec F1b §3.6) ─────────────────────────────────────

    /// Runs each command through a real `/bin/sh` with `path` as its PATH:
    /// what the remote login shell does with the one command a messages call
    /// sends.
    struct LocalShell {
        path: String,
    }

    #[async_trait::async_trait]
    impl RemoteExec for LocalShell {
        async fn run(&self, remote: &str) -> Result<RemoteOutput, RemoteExecError> {
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(remote)
                .env("PATH", &self.path)
                .output()
                .map_err(|e| RemoteExecError::Spawn(e.to_string()))?;
            Ok(RemoteOutput {
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                success: out.status.success(),
            })
        }
        fn spawn_lines(&self, _r: &str) -> Result<LineStream, RemoteExecError> {
            unimplemented!("not used by messages")
        }
        async fn run_bytes(
            &self,
            _c: &str,
            _s: Option<Vec<u8>>,
        ) -> Result<Vec<u8>, RemoteExecError> {
            unimplemented!("not used by messages")
        }
    }

    /// A fake remote `rupu` in a fresh bin dir: `__features` runs
    /// `features`; `__message` writes its argv, one NUL-terminated word each,
    /// to `<bin>/argv`, then runs `reply`.
    fn fake_message_rupu(features: &str, reply: &str) -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let rupu = bin.path().join("rupu");
        std::fs::write(
            &rupu,
            format!(
                "#!/bin/sh\nif [ \"$1\" = __features ]; then {features}; exit 0; fi\n\
                 printf '%s\\0' \"$@\" > '{argv}'\n{reply}\n",
                argv = bin.path().join("argv").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&rupu, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn shell_conn(path: String) -> (SshHostConnector, tempfile::TempDir) {
        let (conn, _store, tmp) = make_conn(std::sync::Arc::new(LocalShell { path }));
        (conn, tmp)
    }

    fn recorded_argv(bin: &tempfile::TempDir) -> Option<Vec<String>> {
        let raw = std::fs::read(bin.path().join("argv")).ok()?;
        Some(
            raw.split(|b| *b == 0)
                .filter(|w| !w.is_empty())
                .map(|w| String::from_utf8(w.to_vec()).unwrap())
                .collect(),
        )
    }

    /// A send reaches the remote `rupu __message send` as the words it was
    /// given — a body with quotes, a newline, a `$` and a leading `-` is one
    /// `--body=` word — and a list as its query's flags; each reply is read
    /// back typed.
    #[tokio::test]
    async fn messages_reach_the_remote_helper_word_for_word() {
        let report =
            serde_json::to_string(&crate::node::protocol::FeaturesReport::current()).unwrap();
        let reply = r#"{"id":"msg_01X","delivery":{"resolved":["lynx#1"]}}"#;
        let bin = fake_message_rupu(&format!("echo '{report}'"), &format!("echo '{reply}'"));
        let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
        let body = "-it's \"done\"\nsecond line $HOME `x`";
        let sent = conn
            .send_operator_message(
                "run_01MSG",
                OperatorMessageRequest {
                    expected_run_id: None,
                    to: Some("lynx#1".into()),
                    body: body.into(),
                    urgent: true,
                    viewer: Some("matt".into()),
                    client: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(sent.id, "msg_01X");
        assert_eq!(sent.delivery.resolved, vec!["lynx#1".to_string()]);
        assert_eq!(
            recorded_argv(&bin).unwrap(),
            vec![
                "__message".to_string(),
                "send".into(),
                "run_01MSG".into(),
                format!("--body={body}"),
                "--to=lynx#1".into(),
                "--urgent".into(),
                "--viewer=matt".into(),
            ]
        );

        let view = r#"{"participants":[],"messages":[],"legacy":false,"space":"absent"}"#;
        let bin = fake_message_rupu(&format!("echo '{report}'"), &format!("echo '{view}'"));
        let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
        let got = conn
            .list_messages(
                "af_01MSG",
                ViewQuery {
                    after: Some("msg_01A".into()),
                    limit: 20,
                    kinds: Some(vec![
                        rupu_fleet::MessageKind::Direct,
                        rupu_fleet::MessageKind::Operator,
                    ]),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            got.space,
            rupu_runtime::services::operator::SpacePresence::Absent
        );
        assert_eq!(
            recorded_argv(&bin).unwrap(),
            [
                "__message",
                "list",
                "af_01MSG",
                "--after=msg_01A",
                "--limit=20",
                "--kind=direct,operator"
            ]
        );
        let all = ViewQuery {
            after: None,
            limit: usize::MAX,
            kinds: None,
        };
        conn.list_messages("af_01MSG", all).await.unwrap();
        assert_eq!(
            recorded_argv(&bin).unwrap(),
            ["__message", "list", "af_01MSG"]
        );
    }

    /// Only a remote whose `rupu __features` lists `run.messages` runs `rupu
    /// __message`; any other is `Unsupported` with why, and runs nothing.
    #[tokio::test]
    async fn messages_run_only_on_a_remote_advertising_them() {
        let request = || OperatorMessageRequest {
            expected_run_id: None,
            to: None,
            body: "x".into(),
            urgent: false,
            viewer: None,
            client: None,
        };
        let cases = [
            (
                "rupu listing other features",
                r#"echo '{"features":["run.list"]}'"#,
                true,
                "predates `run.messages`",
            ),
            (
                "rupu predating __features",
                "echo \"error: unrecognized subcommand '__features'\" >&2; exit 2",
                true,
                "predates `run.messages`",
            ),
            (
                "no rupu on the PATH",
                r#"echo '{"features":["run.messages"]}'"#,
                false,
                "not found on the remote's PATH",
            ),
        ];
        for (why, features, on_path, reason) in cases {
            let bin = fake_message_rupu(features, "echo '{}'");
            let path = if on_path {
                format!("{}:/usr/bin:/bin", bin.path().display())
            } else {
                "/usr/bin:/bin".to_string()
            };
            let (conn, _tmp) = shell_conn(path);
            let err = conn
                .send_operator_message("run_01MSG", request())
                .await
                .unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Unsupported(m) if m.contains(reason)),
                "{why}: {err:?}"
            );
            assert_eq!(recorded_argv(&bin), None, "{why}: `__message` never ran");
        }
    }

    #[tokio::test]
    async fn expected_run_messages_require_the_remote_guard_and_keep_the_exact_argv() {
        let request = OperatorMessageRequest {
            expected_run_id: Some("sub_one".into()),
            to: Some("lynx#1".into()),
            body: "guarded".into(),
            urgent: false,
            viewer: None,
            client: None,
        };
        for features in [
            vec!["run.messages"],
            vec!["run.messages.expected_run"],
            vec![],
        ] {
            let report = serde_json::json!({"features":features});
            let bin = fake_message_rupu(&format!("echo '{report}'"), "echo '{}'");
            let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
            assert!(matches!(
                conn.send_operator_message("run_01MSG", request.clone())
                    .await,
                Err(HostConnectorError::Unsupported(_))
            ));
            assert_eq!(
                recorded_argv(&bin),
                None,
                "a missing guard never runs the send helper"
            );
        }
        let report =
            serde_json::to_string(&crate::node::protocol::FeaturesReport::current()).unwrap();
        let reply = r#"{"id":"msg_guarded","delivery":{"resolved":["lynx#1"]}}"#;
        let bin = fake_message_rupu(&format!("echo '{report}'"), &format!("echo '{reply}'"));
        let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
        let sent = conn
            .send_operator_message("ses_01MSG", request.clone())
            .await
            .unwrap();
        assert_eq!(sent.id, "msg_guarded");
        assert_eq!(
            recorded_argv(&bin).unwrap(),
            [
                "__message",
                "send",
                "ses_01MSG",
                "--body=guarded",
                "--to=lynx#1",
                "--expected-run-id=sub_one"
            ]
        );

        let bin = fake_message_rupu(
            &format!("echo '{report}'"),
            r#"echo '{"error":{"code":"not_live","message":"recipient changed"}}'; exit 3"#,
        );
        let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
        assert!(
            matches!(conn.send_operator_message("af_01MSG", request).await,
            Err(HostConnectorError::Remote(409, message)) if message == "recipient changed")
        );
        assert!(recorded_argv(&bin)
            .unwrap()
            .contains(&"--expected-run-id=sub_one".into()));
    }

    /// The helper's `{"error": …}` reply (exit 3) keeps its code's status;
    /// an ssh that never reached the remote is `Unreachable`.
    #[tokio::test]
    async fn a_remote_message_refusal_keeps_its_status() {
        let report =
            serde_json::to_string(&crate::node::protocol::FeaturesReport::current()).unwrap();
        let refusal = |code: &str| {
            let bin = fake_message_rupu(
                &format!("echo '{report}'"),
                &format!(r#"echo '{{"error":{{"code":"{code}","message":"why not"}}}}'; exit 3"#),
            );
            let (conn, tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
            (conn, tmp, bin)
        };
        let send = OperatorMessageRequest {
            expected_run_id: None,
            to: None,
            body: "x".into(),
            urgent: false,
            viewer: None,
            client: None,
        };
        let (conn, _t, _b) = refusal("not_live");
        assert!(matches!(
            conn.send_operator_message("run_01MSG", send.clone()).await,
            Err(HostConnectorError::Remote(409, m)) if m == "why not"
        ));
        let (conn, _t, _b) = refusal("log_full");
        assert!(matches!(
            conn.send_operator_message("run_01MSG", send.clone()).await,
            Err(HostConnectorError::Remote(409, _))
        ));
        let (conn, _t, _b) = refusal("not_found");
        assert!(matches!(
            conn.send_operator_message("run_01MSG", send.clone()).await,
            Err(HostConnectorError::NotFound(m)) if m == "why not"
        ));
        let (conn, _t, _b) = refusal("invalid");
        assert!(matches!(
            conn.send_operator_message("run_01MSG", send.clone()).await,
            Err(HostConnectorError::Invalid(_))
        ));
        let (conn, _t, _b) = refusal("internal");
        assert!(matches!(
            conn.send_operator_message("run_01MSG", send.clone()).await,
            Err(HostConnectorError::Remote(500, m)) if m == "host host_abc: why not"
        ));

        let (conn, _store, _tmp) = make_conn(std::sync::Arc::new(FakeExec::offline(
            "ssh: connect to host h port 22: Connection refused",
        )));
        assert!(matches!(
            conn.send_operator_message("run_01MSG", send).await,
            Err(HostConnectorError::Unreachable(_))
        ));
    }

    /// A board read runs `rupu __board <id>` only on a remote whose `rupu
    /// __features` lists `run.board`, and reads its view or its refusal.
    #[tokio::test]
    async fn the_board_runs_only_on_a_remote_advertising_it() {
        let report =
            serde_json::to_string(&crate::node::protocol::FeaturesReport::current()).unwrap();
        let view = r#"{"claims":[],"directives":[],"journal":true}"#;
        let bin = fake_message_rupu(&format!("echo '{report}'"), &format!("echo '{view}'"));
        let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
        let got = conn.run_board("run_01BOARD").await.unwrap();
        assert!(got.journal && got.claims.is_empty());
        assert_eq!(recorded_argv(&bin).unwrap(), ["__board", "run_01BOARD"]);

        let bin = fake_message_rupu(
            &format!("echo '{report}'"),
            r#"echo '{"error":{"code":"not_found","message":"no run"}}'; exit 3"#,
        );
        let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
        assert!(matches!(
            conn.run_board("run_01BOARD").await,
            Err(HostConnectorError::NotFound(m)) if m == "no run"
        ));

        let bin = fake_message_rupu(r#"echo '{"features":["run.messages"]}'"#, "echo '{}'");
        let (conn, _tmp) = shell_conn(format!("{}:/usr/bin:/bin", bin.path().display()));
        let err = conn.run_board("run_01BOARD").await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m) if m.contains("predates `run.board`")),
            "{err:?}"
        );
        assert_eq!(recorded_argv(&bin), None, "`__board` never ran");
        assert!(matches!(
            conn.run_board("af_01BOARD").await,
            Err(HostConnectorError::NotFound(_))
        ));
    }
}

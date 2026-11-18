//! `bash` tool — execute a shell command in the workspace cwd with a
//! controlled environment.
//!
//! Security model:
//! - **cwd is locked** to the `workspace_path` from `ToolContext` —
//!   commands cannot inherit an arbitrary cwd from agent input.
//! - **Environment is cleared** then repopulated with `PATH`, `HOME`,
//!   `USER`, `TERM`, `LANG` (always allowed) plus `bash_env_allowlist`
//!   names (per-workspace). Other inherited env vars are dropped.
//! - **Runtime scope is per invocation**: managed ownership, RUPU_HOME and run
//!   identity cannot be imported through that allowlist. The assembler's
//!   trusted context applies them last, including explicit unowned scope.
//! - **A call that ends early** — its timeout fires, or its future is
//!   dropped (an MCP `notifications/cancelled`, a run stopping) — kills the
//!   shell and everything it started ([`crate::proc_tree::kill_tree`]), not
//!   just the shell. A timeout's `tool_result` carries
//!   `error: Some("timeout after Ns")`.
//!
//! Exit codes: a non-zero exit is NOT a tool error. The tool succeeds
//! (Ok(ToolOutput { error: None, ... })) and the agent sees the exit
//! code via the `CommandRun` derived event.

use crate::catalog::ToolCatalog;
use crate::coverage_emit::{attribution_from, emit};
use crate::descriptor::{Effect, Service, ToolDescriptor};
use crate::tool::{DerivedEvent, Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use chrono::Utc;
use rupu_coverage::FileTouchEvent;
use serde::Deserialize;
use serde_json::Value;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

#[derive(Deserialize)]
struct Input {
    command: String,
}

/// Owns one tracked capture call and guarantees `finished()` fires exactly
/// once — on every return path and when the `invoke` future is dropped
/// mid-await (a run cancelled while a bash call is in flight).
struct CaptureGuard(Option<Box<dyn rupu_netflow::CaptureCall>>);

impl CaptureGuard {
    fn shell_prefix(&self) -> Option<String> {
        self.0.as_ref().and_then(|c| c.shell_prefix())
    }

    fn spawned(&mut self, pid: u32) {
        if let Some(c) = self.0.as_mut() {
            c.spawned(pid);
        }
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            c.finished();
        }
    }
}

/// Owns the call's shell. Dropped while the shell is still running (the
/// call timed out, or the `invoke` future was dropped), it kills the shell's
/// whole tree before the `Child` handle drops: `kill_on_drop` alone would
/// SIGKILL only the shell and orphan what it started.
struct ShellGuard(Child);

impl Drop for ShellGuard {
    fn drop(&mut self) {
        // `try_wait` is `Some` once the shell has been reaped, when its pid
        // may already name another process: never signal it then.
        if let (Ok(None), Some(pid)) = (self.0.try_wait(), self.0.id()) {
            crate::proc_tree::kill_tree(pid);
        }
    }
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut buf).await?;
    }
    Ok(buf)
}

/// Names, in a process a launched child spawned, the child's run: set on
/// the child's own command by its launcher and inherited below it, so the
/// sweep can tell a crashed child's leftover processes from strangers.
pub const RUN_ID_ENV: &str = "RUPU_RUN_ID";

/// Always-forwarded environment variables (in addition to the
/// workspace-configured allowlist).
const ALWAYS_ALLOWED_ENV: &[&str] = &["PATH", "HOME", "USER", "TERM", "LANG", RUN_ID_ENV];

fn configure_environment(
    command: &mut Command,
    ctx: &ToolContext,
    inherited: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> std::io::Result<()> {
    command.env_clear();
    for key in ALWAYS_ALLOWED_ENV
        .iter()
        .copied()
        .chain(ctx.workspace.bash.env_allowlist.iter().map(String::as_str))
    {
        if !crate::SubprocessEnvironment::is_reserved(key) {
            if let Some(value) = inherited(key) {
                command.env(key, value);
            }
        }
    }
    ctx.services
        .subprocess_environment
        .apply(command.as_std_mut(), &ctx.identity.run_id)
}

/// Whether `word` is a `NAME=value` shell environment-assignment prefix.
fn is_env_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            let mut chars = name.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// rupu's native agent tools are NOT shell programs — there is no executable,
/// module or endpoint by their names. When a run offers them a model still
/// reaches for bash (`assets.mark --kind ...`, `which asset_mark`, `type
/// report_finding`), so an attempt to run one as a shell command is caught
/// before it spawns and redirected to the structured tool call. The names are
/// [`ToolCatalog::non_shell_names`] (canonical and legacy), so the list can't
/// drift from the catalog.
///
/// If `command` tries to run one of those names as a shell
/// program — in command position, or as the subject of `which`/`type`/
/// `command -v` — return that tool's name. Only command-position matches
/// count: a reserved name that is merely an argument (`grep report_finding
/// log.jsonl`, `echo asset_mark`) is left alone.
fn reserved_native_tool_as_command(command: &str) -> Option<&'static str> {
    let is_reserved = |tok: &str| -> Option<&'static str> {
        let name = tok.rsplit('/').next().unwrap_or(tok);
        ToolCatalog::non_shell_names().find(|&r| r == name)
    };
    // Split on the shell separators that begin a new simple command. `&&`/`||`
    // reduce to the single-char split (the empty segment between them is just
    // skipped), which is all this heuristic needs.
    for segment in command.split([';', '|', '&', '\n']) {
        // Strip a leading `(` (subshell) and whitespace, then any leading
        // `VAR=value` environment assignments, to reach the program word.
        let mut words = segment
            .trim_start_matches(|c: char| c == '(' || c.is_whitespace())
            .split_whitespace()
            .skip_while(|w| is_env_assignment(w));
        let Some(first) = words.next() else {
            continue;
        };
        if let Some(name) = is_reserved(first) {
            return Some(name);
        }
        // `which asset_mark`, `type report_finding`, `command -v asset_mark`.
        if matches!(first, "which" | "type" | "command") {
            for w in words {
                if w.starts_with('-') {
                    continue;
                }
                if let Some(name) = is_reserved(w) {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Bash subprocess tool with timeout, env allowlist, and CommandRun
/// derived event.
#[derive(Debug, Default, Clone)]
pub struct BashTool;

/// This tool's descriptor.
pub static DESCRIPTOR: ToolDescriptor = ToolDescriptor {
    name: "bash",
    aliases: &[],
    effect: Effect::Write,
    needs: &[],
    uses: &[Service::Netflow],
    wildcard: true,
    description: "Execute a shell command with `/bin/sh -c`, starting in the workspace directory. The command runs with a controlled environment (PATH, HOME, USER, TERM, LANG plus a per-workspace allowlist). A command that runs past the run's timeout (120 seconds unless configured) is killed and returns an error. Use this for compilation, tests, git operations, and anything else that needs a shell.",
    input_schema: descriptor_schema,
};

fn descriptor_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "description": "The shell command to execute, e.g. `cargo test`, `git diff HEAD`, `ls -la src/`."
            }
        },
        "required": ["command"]
    })
}

#[async_trait]
impl Tool for BashTool {
    fn descriptor(&self) -> &'static ToolDescriptor {
        &DESCRIPTOR
    }

    async fn invoke(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let started = Instant::now();
        let i: Input =
            serde_json::from_value(input).map_err(|e| ToolError::InvalidInput(e.to_string()))?;

        // Guard: a native rupu tool invoked as a shell command. This never
        // runs, so it is checked before any capture or spawn — the model gets
        // a corrective message pointing it at the structured tool call (a
        // recoverable tool result, not a hard run error).
        if let Some(tool) = reserved_native_tool_as_command(&i.command) {
            return Ok(ToolOutput {
                stdout: String::new(),
                error: Some(format!(
                    "`{tool}` is a native rupu tool, not a shell command — there is no \
                     `{tool}` executable, module or endpoint. If this run offers it, invoke \
                     it as a structured tool call (like `read_file`), not through bash."
                )),
                duration_ms: started.elapsed().as_millis() as u64,
                derived: None,
                structured: None,
            });
        }

        // Subprocess network capture: only when a backend, a sink, the run
        // id and the tool-call id are all present. Otherwise the exact
        // pre-capture path runs.
        let run_id = Some(&ctx.identity.run_id).filter(|id| !id.is_empty());
        let mut capture_call: Option<CaptureGuard> = match (
            ctx.services.net_capture.as_ref(),
            ctx.services.netflow_sink.as_ref(),
            run_id,
            ctx.call.tool_call_id.as_ref(),
        ) {
            (Some(capture), Some(sink), Some(run_id), Some(tool_call_id)) => Some(CaptureGuard(
                Some(capture.begin(rupu_netflow::CallAttribution {
                    run_id: run_id.clone(),
                    step_id: None,
                    agent: Some(ctx.identity.agent.clone()).filter(|a| !a.is_empty()),
                    codename: ctx.identity.codename.clone(),
                    tool_call_id: tool_call_id.clone(),
                    sink: sink.clone(),
                })),
            )),
            _ => None,
        };
        let script = match capture_call.as_ref().and_then(|g| g.shell_prefix()) {
            Some(prefix) => format!("{prefix}\n{}", i.command),
            None => i.command.clone(),
        };

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(&script);
        cmd.current_dir(&ctx.workspace.path);
        configure_environment(&mut cmd, ctx, |key| std::env::var_os(key))
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        let mut shell = match cmd.spawn() {
            Ok(child) => ShellGuard(child),
            Err(e) => return Err(ToolError::Execution(e.to_string())),
        };
        if let (Some(guard), Some(pid)) = (capture_call.as_mut(), shell.0.id()) {
            guard.spawned(pid);
        }
        let timeout_dur = Duration::from_secs(ctx.workspace.bash.timeout_secs);

        // `shell` kills the shell's tree and then `capture_call` (if any)
        // finishes as they drop: on every return path, and also if this
        // future is dropped mid-await (a cancelled run).
        let stdout = shell.0.stdout.take();
        let stderr = shell.0.stderr.take();
        let waited = timeout(timeout_dur, async {
            tokio::try_join!(shell.0.wait(), read_all(stdout), read_all(stderr))
        })
        .await;
        match waited {
            Ok(Ok((status, stdout, stderr))) => {
                let out = std::process::Output {
                    status,
                    stdout,
                    stderr,
                };
                let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                let exit_code = out.status.code().unwrap_or(-1);
                let combined = if stderr.is_empty() {
                    stdout.clone()
                } else if stdout.is_empty() {
                    stderr.clone()
                } else {
                    format!("{stdout}\n[stderr]\n{stderr}")
                };

                // Emit Cmd events for tokens that look like existing file paths.
                // Skip flag tokens (starting with '-') and the shell invocation itself.
                for token in i.command.split_whitespace() {
                    if token.starts_with('-') {
                        continue;
                    }
                    let candidate = ctx.workspace.path.join(token);
                    if candidate.is_file() {
                        emit(
                            ctx,
                            FileTouchEvent::Cmd {
                                path: token.to_string(),
                                command: i.command.clone(),
                                tool: "bash".to_string(),
                                attribution: attribution_from(ctx),
                                at: Utc::now(),
                            },
                        )
                        .await;
                    }
                }

                Ok(ToolOutput {
                    stdout: combined,
                    error: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    derived: Some(DerivedEvent::CommandRun {
                        argv: vec!["/bin/sh".into(), "-c".into(), i.command],
                        cwd: ctx.workspace.path.display().to_string(),
                        exit_code,
                        stdout_bytes: out.stdout.len() as u64,
                        stderr_bytes: out.stderr.len() as u64,
                    }),
                    structured: None,
                })
            }
            Ok(Err(e)) => Ok(ToolOutput {
                stdout: String::new(),
                error: Some(format!("wait: {e}")),
                duration_ms: started.elapsed().as_millis() as u64,
                derived: None,
                structured: None,
            }),
            Err(_elapsed) => {
                // Timeout. `shell` kills the shell's tree as it drops.
                Ok(ToolOutput {
                    stdout: String::new(),
                    error: Some(format!(
                        "timeout after {}s",
                        ctx.workspace.bash.timeout_secs
                    )),
                    duration_ms: started.elapsed().as_millis() as u64,
                    derived: None,
                    structured: None,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupu_netflow::{CallAttribution, CaptureCall, MemorySink, SubprocessCapture};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn reserved_allowlist_names_never_restore_a_warm_workers_original_owner() {
        let temp = tempfile::tempdir().unwrap();
        let mut context = ToolContext::in_workspace(temp.path());
        context.workspace.bash.env_allowlist = vec![
            crate::subprocess_environment::MANAGED_CONTEXT_ENV.into(),
            "RUPU_HOME".into(),
            RUN_ID_ENV.into(),
            "VISIBLE_FIXTURE".into(),
        ];
        for (owner, run) in [
            (Some("first-owner"), "first-run"),
            (None, "external-run"),
            (Some("next-owner"), "next-run"),
        ] {
            context.identity_mut().run_id = run.into();
            context.services.subprocess_environment = crate::SubprocessEnvironment::captured(
                temp.path().to_path_buf(),
                owner.map(Into::into),
            );
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(format!(
                "printf '%s|%s|%s|%s' \"${{{}:-unset}}\" \"$RUPU_HOME\" \"${{{RUN_ID_ENV}}}\" \"$VISIBLE_FIXTURE\"",
                crate::subprocess_environment::MANAGED_CONTEXT_ENV,
            ));
            configure_environment(&mut command, &context, |key| {
                Some(
                    match key {
                        "RUPU_HOME" => "/stale-root",
                        "VISIBLE_FIXTURE" => "kept",
                        _ => "stale-owner",
                    }
                    .into(),
                )
            })
            .unwrap();
            let result = command.output().await.unwrap();
            assert!(result.status.success());
            assert_eq!(
                String::from_utf8(result.stdout).unwrap(),
                format!(
                    "{}|{}|{run}|kept",
                    owner.unwrap_or("unset"),
                    temp.path().display(),
                )
            );
        }
    }

    #[derive(Default)]
    struct Log {
        begun: Vec<(String, String)>,
        pids: Vec<u32>,
        finished: u32,
        events: Vec<&'static str>,
    }

    struct Recorder {
        prefix: Option<String>,
        log: Arc<Mutex<Log>>,
    }

    struct RecordedCall {
        prefix: Option<String>,
        log: Arc<Mutex<Log>>,
    }

    impl SubprocessCapture for Recorder {
        fn begin(&self, call: CallAttribution) -> Box<dyn CaptureCall> {
            let mut l = self.log.lock().unwrap();
            l.events.push("begin");
            l.begun.push((call.run_id, call.tool_call_id));
            drop(l);
            Box::new(RecordedCall {
                prefix: self.prefix.clone(),
                log: self.log.clone(),
            })
        }
        fn run_finished(&self, _run_id: &str) {}
    }

    impl CaptureCall for RecordedCall {
        fn shell_prefix(&self) -> Option<String> {
            self.prefix.clone()
        }
        fn spawned(&mut self, pid: u32) {
            let mut l = self.log.lock().unwrap();
            l.events.push("spawned");
            l.pids.push(pid);
        }
        fn finished(self: Box<Self>) {
            let mut l = self.log.lock().unwrap();
            l.events.push("finished");
            l.finished += 1;
        }
    }

    fn ctx(dir: &std::path::Path, capture: Option<Recorder>) -> ToolContext {
        let mut c = ToolContext::in_workspace(dir);
        if let Some(r) = capture {
            c.services.net_capture = Some(Arc::new(r));
            c.services.netflow_sink = Some(Arc::new(MemorySink::default()));
            c.identity_mut().run_id = "run-x".into();
            c.call.tool_call_id = Some("toolu_1".into());
        }
        c
    }

    #[tokio::test]
    async fn drives_capture_around_the_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let c = ctx(
            dir.path(),
            Some(Recorder {
                prefix: None,
                log: log.clone(),
            }),
        );
        let out = BashTool
            .invoke(serde_json::json!({"command": "echo $$"}), &c)
            .await
            .unwrap();
        let l = log.lock().unwrap();
        assert_eq!(l.begun, vec![("run-x".to_string(), "toolu_1".to_string())]);
        assert_eq!(l.pids.len(), 1);
        assert!(l.pids[0] > 0);
        // The recorded pid is the shell's own pid, not a stray.
        assert_eq!(out.stdout.trim(), l.pids[0].to_string(), "{out:?}");
        assert_eq!(l.finished, 1);
        assert_eq!(l.events, vec!["begin", "spawned", "finished"]);
    }

    #[tokio::test]
    async fn shell_prefix_is_prepended() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let c = ctx(
            dir.path(),
            Some(Recorder {
                prefix: Some("export RUPU_MARK=1".into()),
                log: log.clone(),
            }),
        );
        let out = BashTool
            .invoke(serde_json::json!({"command": "echo \"m=$RUPU_MARK\""}), &c)
            .await
            .unwrap();
        assert!(out.stdout.contains("m=1"), "{out:?}");
        // The derived event still records the original command.
        match out.derived {
            Some(DerivedEvent::CommandRun { argv, .. }) => {
                assert_eq!(argv[2], "echo \"m=$RUPU_MARK\"");
            }
            other => panic!("unexpected derived: {other:?}"),
        }
        assert_eq!(log.lock().unwrap().finished, 1);
    }

    #[tokio::test]
    async fn finished_runs_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let mut c = ctx(
            dir.path(),
            Some(Recorder {
                prefix: None,
                log: log.clone(),
            }),
        );
        c.workspace.bash.timeout_secs = 1;
        let out = BashTool
            .invoke(serde_json::json!({"command": "sleep 5"}), &c)
            .await
            .unwrap();
        assert!(out.error.unwrap().contains("timeout"));
        assert_eq!(log.lock().unwrap().finished, 1);
    }

    #[tokio::test]
    async fn spawn_failure_still_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let mut c = ctx(
            &dir.path().join("does-not-exist"),
            Some(Recorder {
                prefix: None,
                log: log.clone(),
            }),
        );
        c.workspace.path = dir.path().join("does-not-exist");
        let res = BashTool
            .invoke(serde_json::json!({"command": "echo hi"}), &c)
            .await;
        assert!(res.is_err(), "{res:?}");
        let l = log.lock().unwrap();
        assert_eq!(l.finished, 1);
        assert_eq!(l.events, vec!["begin", "finished"]);
    }

    #[tokio::test]
    async fn dropped_future_still_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let c = ctx(
            dir.path(),
            Some(Recorder {
                prefix: None,
                log: log.clone(),
            }),
        );
        let fut = BashTool.invoke(serde_json::json!({"command": "sleep 5"}), &c);
        let _ = tokio::time::timeout(Duration::from_millis(300), fut).await;
        let l = log.lock().unwrap();
        assert_eq!(l.events, vec!["begin", "spawned", "finished"]);
    }

    #[tokio::test]
    async fn no_capture_means_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), None);
        let out = BashTool
            .invoke(serde_json::json!({"command": "echo hi"}), &c)
            .await
            .unwrap();
        assert!(out.stdout.contains("hi"));
        assert!(out.error.is_none());
    }

    #[test]
    fn reserved_native_tool_detected_in_command_position() {
        // Direct invocation, with/without args and with a path or env prefix.
        for cmd in [
            "asset_mark",
            "asset_mark --kind network:host",
            "./asset_mark --kind x",
            "/usr/local/bin/report_finding",
            "FOO=1 BAR=2 asset_mark --kind x",
            "(asset_mark --kind x)",
        ] {
            assert!(
                reserved_native_tool_as_command(cmd).is_some(),
                "should flag: {cmd:?}"
            );
        }
        // After a shell separator (a new simple command begins there).
        assert_eq!(
            reserved_native_tool_as_command("nmap -sn 10.0.0.0/24 | asset_mark"),
            Some("asset_mark")
        );
        assert_eq!(
            reserved_native_tool_as_command("echo done && report_finding"),
            Some("report_finding")
        );
        assert_eq!(
            reserved_native_tool_as_command("cd /tmp; coverage_status"),
            Some("coverage_status")
        );
        // `which`/`type`/`command -v` probing for the "binary".
        assert_eq!(
            reserved_native_tool_as_command("which asset_mark coverage_status"),
            Some("asset_mark")
        );
        assert_eq!(
            reserved_native_tool_as_command("type report_finding"),
            Some("report_finding")
        );
        assert_eq!(
            reserved_native_tool_as_command("command -v asset_mark"),
            Some("asset_mark")
        );
        // Canonical catalog names are caught as their legacy aliases are.
        assert_eq!(
            reserved_native_tool_as_command("findings.report --scope repo"),
            Some("findings.report")
        );
        assert_eq!(
            reserved_native_tool_as_command("which assets.mark"),
            Some("assets.mark")
        );
    }

    #[test]
    fn plain_word_tool_names_stay_runnable_commands() {
        // `join` and `grep` are rupu tools AND real programs: never reserved.
        for cmd in ["join a.txt b.txt", "grep -r x .", "glob"] {
            assert_eq!(reserved_native_tool_as_command(cmd), None, "{cmd:?}");
        }
    }

    #[test]
    fn reserved_name_as_a_mere_argument_is_allowed() {
        // A reserved name that is an argument, not a program, must NOT be
        // flagged — these are legitimate shell commands.
        for cmd in [
            "grep report_finding .rupu/coverage/t/findings.jsonl",
            "echo asset_mark",
            "cat coverage_status.txt",
            "cargo test",
            "nmap -sV 10.0.0.1",
            "ls -la",
        ] {
            assert_eq!(
                reserved_native_tool_as_command(cmd),
                None,
                "should allow: {cmd:?}"
            );
        }
    }

    #[tokio::test]
    async fn invoking_a_native_tool_via_bash_is_refused_with_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), None);
        let out = BashTool
            .invoke(
                serde_json::json!({"command": "asset_mark --kind network:host"}),
                &c,
            )
            .await
            .unwrap();
        let err = out
            .error
            .as_ref()
            .expect("a native-tool bash call is refused");
        assert!(err.contains("native rupu tool"), "{err}");
        assert!(err.contains("asset_mark"), "{err}");
        // The command never ran: no CommandRun was derived.
        assert!(out.derived.is_none(), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
    }
}

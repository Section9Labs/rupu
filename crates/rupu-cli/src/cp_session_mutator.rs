//! `cp serve` adapter for rupu-cp's `SessionMutator` port. Shells
//! `rupu session archive|restore|delete|stop|hibernate <id>` using this same binary,
//! and starts `rupu session compact <id>` detached.

use std::path::{Path, PathBuf};

use rupu_cp::session_mutator::{SessionAction, SessionMutateError, SessionMutator};
use rupu_runtime::argv::{RunArgv, SessionCompact};
use rupu_runtime::spawn::{spawn_detached, SpawnSpec, SpawnStdio};

/// Shells `rupu session archive|restore|delete|stop <id>` children. `exe` is the
/// path to the running `rupu` binary (resolved via `std::env::current_exe()`
/// in `cp serve`).
pub struct SubprocessSessionMutator {
    pub exe: PathBuf,
}

/// Build the argv (after the executable) for a session mutation.
///
/// For `Delete` we always pass `--force` because the CP UI presents its own
/// confirmation step before invoking the endpoint.
pub(crate) fn build_argv(id: &str, action: SessionAction) -> Vec<String> {
    let mut argv = vec![
        "session".to_string(),
        action.as_str().to_string(),
        id.to_string(),
    ];
    if action == SessionAction::Delete {
        argv.push("--force".to_string());
    }
    argv
}

/// Map a failed child's stderr to the right error variant.
///
/// Real CLI messages (from `crates/rupu-cli/src/cmd/session.rs`):
/// - `"unknown session: {id}"` → [`SessionMutateError::NotFound`]
/// - `"session {id} is already archived"` → [`SessionMutateError::Invalid`]
/// - `"session {id} is already active"` → [`SessionMutateError::Invalid`]
/// - `"session delete requires --force"` → [`SessionMutateError::Invalid`]
/// - `"cannot {action} session {id} while the worker is still running"` →
///   [`SessionMutateError::Invalid`]
/// - `"session stop does not support archived sessions; …"` →
///   [`SessionMutateError::Invalid`]
/// - `"cannot hibernate session {id}: …"` → [`SessionMutateError::Invalid`]
/// - anything else → [`SessionMutateError::Failed`]
pub(crate) fn classify_failure(action: SessionAction, stderr: &str) -> SessionMutateError {
    // The message without the `[error] ` label the CLI prints, as the
    // session sender's errors read: it is what the API body and the web show.
    let message = crate::cp_session_sender::cli_failure(stderr.as_bytes(), "");
    let s = message.to_ascii_lowercase();
    if s.contains("unknown session") {
        SessionMutateError::NotFound(message)
    } else if s.contains("already archived")
        || s.contains("already active")
        || s.contains("requires --force")
        || s.contains("while the worker is still running")
        || s.contains("does not support archived sessions")
        || s.contains("is being compacted")
        || s.contains("cannot hibernate")
    {
        SessionMutateError::Invalid(message)
    } else {
        SessionMutateError::Failed {
            action: action.as_str(),
            message: if message.is_empty() {
                "session command failed".into()
            } else {
                message
            },
        }
    }
}

#[async_trait::async_trait]
impl SessionMutator for SubprocessSessionMutator {
    fn supports_managed_admission(&self) -> bool {
        true
    }

    fn supports_commands(&self) -> bool {
        true
    }
    async fn command(
        &self,
        global: &Path,
        id: &str,
        command: rupu_runtime::session_commands::AttachCommand,
    ) -> Result<rupu_cp::session_commands::CommandOutput, rupu_cp::session_commands::CommandError>
    {
        crate::cp_session_commands::execute(&self.exe, global, id, command).await
    }

    async fn mutate(&self, id: &str, action: SessionAction) -> Result<(), SessionMutateError> {
        let argv = build_argv(id, action);
        let out = tokio::process::Command::new(&self.exe)
            .args(&argv)
            .output()
            .await
            .map_err(|e| SessionMutateError::Failed {
                action: action.as_str(),
                message: e.to_string(),
            })?;
        if out.status.success() {
            return Ok(());
        }
        Err(classify_failure(
            action,
            &String::from_utf8_lossy(&out.stderr),
        ))
    }

    async fn compact(
        &self,
        id: &str,
        compaction_id: &str,
        window: Option<u32>,
        log: &Path,
    ) -> Result<u32, SessionMutateError> {
        spawn_detached(compact_spec(&self.exe, id, compaction_id, window, log))
            .map(|s| s.pid)
            .map_err(|e| SessionMutateError::Failed {
                action: "compact",
                message: e.to_string(),
            })
    }
}

/// `rupu session compact <id> [--window <window>] --compaction-id
/// <compaction_id>`, its stderr to `log` (its outcome is also recorded in the
/// session's `compaction.result.json`).
pub(crate) fn compact_spec(
    exe: &Path,
    id: &str,
    compaction_id: &str,
    window: Option<u32>,
    log: &Path,
) -> SpawnSpec {
    let mut spec = SpawnSpec::new(
        exe,
        RunArgv::SessionCompact(SessionCompact {
            session_id: id.to_string(),
            window,
            compaction_id: Some(compaction_id.to_string()),
        }),
    );
    spec.stdio = SpawnStdio::Log(log.to_path_buf());
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_includes_force_only_for_delete() {
        assert_eq!(
            build_argv("ses_abc", SessionAction::Archive),
            vec!["session", "archive", "ses_abc"]
        );
        assert_eq!(
            build_argv("ses_abc", SessionAction::Restore),
            vec!["session", "restore", "ses_abc"]
        );
        assert_eq!(
            build_argv("ses_abc", SessionAction::Delete),
            vec!["session", "delete", "ses_abc", "--force"]
        );
        assert_eq!(
            build_argv("ses_abc", SessionAction::Stop),
            vec!["session", "stop", "ses_abc"]
        );
        assert_eq!(
            build_argv("ses_abc", SessionAction::Hibernate),
            vec!["session", "hibernate", "ses_abc"]
        );
    }

    #[test]
    fn compact_runs_detached_with_its_window_and_a_log() {
        let spec = compact_spec(
            Path::new("/bin/rupu"),
            "ses_abc",
            "cmp_1",
            Some(200_000),
            Path::new("/s/compact.log"),
        );
        assert_eq!(
            spec.argv.to_args(),
            [
                "session",
                "compact",
                "--window",
                "200000",
                "--compaction-id",
                "cmp_1",
                "--",
                "ses_abc"
            ]
            .map(std::ffi::OsString::from)
        );
        assert_eq!(spec.stdio, SpawnStdio::Log("/s/compact.log".into()));
        let bare = compact_spec(
            Path::new("/bin/rupu"),
            "ses_abc",
            "cmp_2",
            None,
            Path::new("/l"),
        );
        assert_eq!(
            bare.argv.to_args(),
            [
                "session",
                "compact",
                "--compaction-id",
                "cmp_2",
                "--",
                "ses_abc"
            ]
            .map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn classify_maps_stderr_to_variants() {
        // NotFound: the real message from `read_session`
        assert!(matches!(
            classify_failure(SessionAction::Archive, "unknown session: ses_abc"),
            SessionMutateError::NotFound(_)
        ));
        // Invalid: already archived
        assert!(matches!(
            classify_failure(
                SessionAction::Archive,
                "session ses_abc is already archived"
            ),
            SessionMutateError::Invalid(_)
        ));
        // Invalid: running guard message
        assert!(matches!(
            classify_failure(
                SessionAction::Archive,
                "cannot archive session ses_abc while the worker is still running"
            ),
            SessionMutateError::Invalid(_)
        ));
        // Invalid: stop on an archived session
        assert!(matches!(
            classify_failure(
                SessionAction::Stop,
                "session stop does not support archived sessions; restore the session first"
            ),
            SessionMutateError::Invalid(_)
        ));
        // Invalid: a hibernate refusal
        assert!(matches!(
            classify_failure(
                SessionAction::Hibernate,
                "cannot hibernate session ses_abc: a turn is running"
            ),
            SessionMutateError::Invalid(_)
        ));
        // The CLI's `[error] ` label is not part of the message.
        match classify_failure(
            SessionAction::Hibernate,
            "[error] cannot hibernate session ses_abc: turns are queued\n",
        ) {
            SessionMutateError::Invalid(msg) => {
                assert_eq!(msg, "cannot hibernate session ses_abc: turns are queued")
            }
            other => panic!("{other:?}"),
        }
        // Invalid: already active (restore path)
        assert!(matches!(
            classify_failure(SessionAction::Restore, "session ses_abc is already active"),
            SessionMutateError::Invalid(_)
        ));
        // Failed: unrecognised stderr falls through
        assert!(matches!(
            classify_failure(SessionAction::Delete, "disk error writing metadata"),
            SessionMutateError::Failed { .. }
        ));
    }
}

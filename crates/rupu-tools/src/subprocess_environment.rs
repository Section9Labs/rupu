//! Trusted per-invocation process scope, captured by the runtime before tools
//! execute. This is never deserialized from a tool call or inherited from a
//! long-lived worker's environment.
use std::{ffi::OsString, io, path::PathBuf, process::Command};

pub const MANAGED_CONTEXT_ENV: &str = "RUPU_MANAGED_WORK_CONTEXT";

#[derive(Clone, Default)]
pub struct SubprocessEnvironment {
    global_dir: Option<PathBuf>,
    managed_context: Option<OsString>,
    unavailable: bool,
}

impl std::fmt::Debug for SubprocessEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubprocessEnvironment")
            .field("configured_root", &self.global_dir.is_some())
            .field("managed", &self.managed_context.is_some())
            .field("unavailable", &self.unavailable)
            .finish()
    }
}

impl SubprocessEnvironment {
    /// The caller validates the opaque managed handoff against its durable
    /// ownership journal. `None` explicitly means this invocation is unowned.
    pub fn captured(global_dir: PathBuf, managed_context: Option<OsString>) -> Self {
        Self {
            global_dir: Some(global_dir),
            managed_context,
            unavailable: false,
        }
    }

    /// A non-fallible context factory may preserve a failed authority lookup,
    /// but may never turn that error into permission to run unowned instead.
    pub fn unavailable() -> Self {
        Self {
            unavailable: true,
            ..Self::default()
        }
    }

    pub fn is_reserved(key: &str) -> bool {
        matches!(key, MANAGED_CONTEXT_ENV | "RUPU_HOME") || key == crate::RUN_ID_ENV
    }

    /// Apply after all caller/user environment overlays. Explicit removal is
    /// needed even for commands that otherwise inherit their parent's env.
    pub fn apply(&self, command: &mut Command, run_id: &str) -> io::Result<()> {
        command.env_remove(MANAGED_CONTEXT_ENV);
        command.env_remove("RUPU_HOME");
        command.env_remove(crate::RUN_ID_ENV);
        if self.unavailable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the current run's subprocess ownership could not be verified",
            ));
        }
        if let Some(root) = &self.global_dir {
            command.env("RUPU_HOME", root);
        }
        if let Some(context) = &self.managed_context {
            command.env(MANAGED_CONTEXT_ENV, context);
        }
        if !run_id.is_empty() {
            command.env(crate::RUN_ID_ENV, run_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn value(command: &Command, key: &str) -> Option<OsString> {
        command
            .get_envs()
            .find(|(name, _)| *name == OsStr::new(key))
            .and_then(|(_, value)| value.map(OsString::from))
    }

    #[test]
    fn warm_turns_replace_all_reserved_authority_without_process_mutation() {
        let mut command = Command::new("/bin/sh");
        command
            .env(MANAGED_CONTEXT_ENV, "stale-worker")
            .env("RUPU_HOME", "/wrong")
            .env(crate::RUN_ID_ENV, "original-worker-run");
        let first =
            SubprocessEnvironment::captured("/configured".into(), Some("first-owner".into()));
        first.apply(&mut command, "first-run").unwrap();
        assert_eq!(
            value(&command, MANAGED_CONTEXT_ENV),
            Some("first-owner".into())
        );
        let external = SubprocessEnvironment::captured("/configured".into(), None);
        external.apply(&mut command, "external-run").unwrap();
        assert_eq!(value(&command, MANAGED_CONTEXT_ENV), None);
        assert_eq!(value(&command, "RUPU_HOME"), Some("/configured".into()));
        assert_eq!(
            value(&command, crate::RUN_ID_ENV),
            Some("external-run".into())
        );
        let next = SubprocessEnvironment::captured("/next-root".into(), Some("next-owner".into()));
        next.apply(&mut command, "next-run").unwrap();
        assert_eq!(
            value(&command, MANAGED_CONTEXT_ENV),
            Some("next-owner".into())
        );
        assert_eq!(value(&command, "RUPU_HOME"), Some("/next-root".into()));
        assert_eq!(value(&command, crate::RUN_ID_ENV), Some("next-run".into()));
    }

    #[test]
    fn unavailable_authority_cannot_fall_back_to_ambient_owner() {
        let mut command = Command::new("/bin/sh");
        command.env(MANAGED_CONTEXT_ENV, "stale-worker");
        assert!(SubprocessEnvironment::unavailable()
            .apply(&mut command, "run")
            .is_err());
        assert_eq!(value(&command, MANAGED_CONTEXT_ENV), None);
    }

    #[test]
    fn debug_output_does_not_expose_handoff_or_storage_path() {
        let bound = SubprocessEnvironment::captured(
            "/private/project".into(),
            Some("private-stamp".into()),
        );
        let debug = format!("{bound:?}");
        assert!(!debug.contains("private"));
        assert!(debug.contains("managed: true"));
    }
}

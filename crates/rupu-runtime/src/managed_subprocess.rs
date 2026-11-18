//! Capture subprocess ownership at the actual invocation's execution scope.
//! Tools carry the resulting value across async task boundaries instead of
//! consulting a warm worker's original environment when a command is spawned.
use std::{io, path::Path};

pub fn capture(global: Option<&Path>) -> io::Result<rupu_tools::SubprocessEnvironment> {
    capture_context(global, crate::managed_work::Context::current()?)
}

fn capture_context(
    global: Option<&Path>,
    context: Option<crate::managed_work::Context>,
) -> io::Result<rupu_tools::SubprocessEnvironment> {
    let Some(context) = context else {
        return Ok(match global {
            Some(global) => rupu_tools::SubprocessEnvironment::captured(global.to_path_buf(), None),
            None => rupu_tools::SubprocessEnvironment::default(),
        });
    };
    if let Some(global) = global {
        if global.canonicalize()? != context.global_dir {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "subprocess storage scope differs from the admitted execution",
            ));
        }
    }
    let values = context.child_env()?;
    let handoff = values.into_iter().find_map(|(key, value)| {
        (key == crate::managed_work::MANAGED_CONTEXT_ENV).then_some(value)
    });
    let handoff = handoff.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "managed subprocess handoff is missing",
        )
    })?;
    Ok(rupu_tools::SubprocessEnvironment::captured(
        context.global_dir,
        Some(handoff),
    ))
}

/// Workflow command steps also apply the active execution after user env
/// overlays; explicit unowned scope clears any original worker authority.
pub fn apply_current(command: &mut std::process::Command) -> io::Result<()> {
    let context = crate::managed_work::Context::current()?;
    if context.is_none() {
        // An unowned workflow may intentionally select its own storage via
        // RUPU_HOME. A storage path is not ownership. Preserve that selection
        // while refusing an inherited/overridden managed capability and run ID.
        command.env_remove(crate::managed_work::MANAGED_CONTEXT_ENV);
        command.env_remove(rupu_tools::RUN_ID_ENV);
        return Ok(());
    }
    let owner = context
        .as_ref()
        .map(|context| context.owner_stamp())
        .transpose()?
        .flatten();
    let environment = capture_context(None, context)?;
    environment.apply(
        command,
        owner
            .as_ref()
            .map(|owner| owner.target.as_str())
            .unwrap_or(""),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::managed_work::{self, Context};
    use std::{ffi::OsStr, process::Command};

    #[tokio::test]
    async fn captured_turn_scope_survives_spawn_and_external_turn_clears_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let first = root.begin("agent_run", "run_one").unwrap();
        let first_context = first.context();
        drop(first);
        let captured = managed_work::scope(Some(first_context.clone()), async {
            capture(Some(temp.path())).unwrap()
        })
        .await;
        let from_spawn = tokio::spawn(async move {
            let mut command = Command::new("/bin/sh");
            captured.apply(&mut command, "run_one").unwrap();
            command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new(managed_work::MANAGED_CONTEXT_ENV))
                .and_then(|(_, value)| value)
                .unwrap()
                .to_os_string()
        })
        .await
        .unwrap();
        let actual: Context = serde_json::from_str(from_spawn.to_str().unwrap()).unwrap();
        assert_eq!(actual, first_context);
        let external =
            managed_work::scope(None, async { capture(Some(temp.path())).unwrap() }).await;
        let mut command = Command::new("/bin/sh");
        command.env(managed_work::MANAGED_CONTEXT_ENV, from_spawn);
        external.apply(&mut command, "external").unwrap();
        assert!(command.get_envs().any(|(key, value)| key
            == OsStr::new(managed_work::MANAGED_CONTEXT_ENV)
            && value.is_none()));
    }

    #[tokio::test]
    async fn conflicting_configured_storage_never_becomes_an_unowned_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let root = Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        assert!(
            managed_work::scope(Some(root), async { capture(Some(other.path())) })
                .await
                .is_err()
        );
    }
}

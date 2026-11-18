//! CLI entry point and private command-supervisor dispatch. Normal command
//! logic remains in the testable [`rupu_cli::run`] harness.

use std::process::ExitCode;

fn main() -> ExitCode {
    // This private subprocess runs no normal CLI, credential or signal-exit
    // machinery. Its only job is retaining command ownership if a worker dies.
    let mut private_args = std::env::args_os().skip(1);
    if private_args.next().as_deref()
        == Some(std::ffi::OsStr::new(
            rupu_tools::command_process::SUPERVISOR_MODE,
        ))
    {
        let status = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .and_then(|runtime| {
                // A blocked stdio forwarding task must not delay process exit.
                let result = runtime.block_on(rupu_cli::managed_command_supervisor::supervise(
                    private_args,
                ));
                runtime.shutdown_background();
                result
            });
        match status {
            Ok(status) => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(signal) = status.signal() {
                        let _ = signal_hook::low_level::emulate_default_handler(signal);
                        let _ = signal_hook::low_level::raise(signal);
                    }
                }
                // No normal CLI exit hooks run in this private helper.
                std::process::exit(status.code().unwrap_or(125));
            }
            Err(error) => {
                eprintln!("command supervisor: {error}");
                std::process::exit(125);
            }
        }
    }
    match std::env::current_exe() {
        Ok(executable) => rupu_tools::command_process::configure_supervisor(executable),
        Err(error) => {
            eprintln!("rupu: cannot locate command supervisor: {error}");
            return ExitCode::FAILURE;
        }
    }
    run_cli()
}

#[tokio::main]
async fn run_cli() -> ExitCode {
    // The dependency tree enables both rustls crypto providers (aws-lc-rs via
    // object_store/reqwest, ring via octocrab/jsonwebtoken), so rustls 0.23
    // cannot auto-select one and panics on first TLS use (e.g. `rupu cp serve`
    // building the SCM registry). Install aws-lc-rs as the process-level
    // default once at startup. `install_default` errors only if a provider is
    // already installed, which is harmless here.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let args = std::env::args().collect::<Vec<_>>();
    let warm_worker = args.get(1).is_some_and(|arg| arg == "session")
        && args.get(2).is_some_and(|arg| arg == "_worker");
    // A managed child carries an exact persisted owner handoff. Reject stale
    // or malformed handoffs before a command can admit more work. Missing
    // ownership preserves ordinary standalone CLI behavior.
    match rupu_runtime::managed_work::Context::from_environment() {
        Ok(Some(context)) => {
            if let Err(error) =
                rupu_runtime::managed_work::set_process_context((!warm_worker).then_some(context))
            {
                eprintln!("error: managed execution context: {error}");
                return ExitCode::FAILURE;
            }
        }
        Ok(None) => (),
        Err(error) => {
            eprintln!("error: managed execution handoff: {error}");
            return ExitCode::FAILURE;
        }
    }

    let code = rupu_cli::run(args).await;
    // Last, before the runtime shuts down and cancels what it still owns:
    // let an OAuth token refresh in flight finish persisting its rotated
    // token (e.g. `rupu workflow run` exiting right after a pause).
    rupu_cli::exit::drain_credential_writes(rupu_cli::exit::CREDENTIAL_WRITE_DRAIN).await;
    // A process that was signalled dies by the signal, never by `code`: the
    // SIGTERM handler thread may still be waiting on the very write this
    // drain just let land, and the command may have returned early because
    // it was terminating. Returns only when no signal arrived.
    rupu_cli::exit::exit_by_signal_if_terminating();
    code
}

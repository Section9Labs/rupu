//! `rupu` CLI entry point. Tiny `tokio::main` wrapper around
//! [`rupu_cli::run`] — keep this file the thinnest possible so the
//! testable harness in `lib.rs` carries the actual logic.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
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

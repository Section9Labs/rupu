//! `rupu-cli` integration tests that mutate process-global state — env vars
//! (`RUPU_HOME`, `RUPU_MOCK_PROVIDER_SCRIPT`, `RUPU_AUTH_FILE`, ...) and the
//! working directory — linked as one test binary.
//!
//! Those mutations reach every thread in the process and every `rupu` child
//! spawned while they are in effect, so EVERY test here holds [`ENV_LOCK`]
//! for its whole body and this binary runs one test at a time. Tests that
//! don't touch process state belong in `tests/it/`, which runs in parallel.
//! `tests/it/test_layout.rs` checks that each test here takes the lock.
//!
//! The binary also never sees the user's real home: the first lock points
//! `HOME` and `RUPU_HOME` at a throwaway directory for the rest of the run
//! ([`TestHome`]), so the CLI this binary runs in process (and the panic
//! hook it installs, which writes crash logs under the global dir) and every
//! `rupu` child it spawns resolve there unless a test names its own. Each
//! guard then checks that the real `~/.rupu` gained no entry.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The one lock over process env + cwd for this binary.
pub static ENV_LOCK: ProcessStateLock = ProcessStateLock(tokio::sync::Mutex::const_new(()));

/// tokio's mutex so async tests can hold it across `.await` (sync tests
/// `blocking_lock()`), and so a panicking test releases it instead of
/// poisoning every test after it.
pub struct ProcessStateLock(tokio::sync::Mutex<()>);

impl ProcessStateLock {
    pub async fn lock(&self) -> ProcessStateGuard<'_> {
        ProcessStateGuard::new(self.0.lock().await)
    }

    pub fn blocking_lock(&self) -> ProcessStateGuard<'_> {
        ProcessStateGuard::new(self.0.blocking_lock())
    }
}

/// Holds [`ENV_LOCK`] and, when dropped (panics included), puts every env
/// var and the cwd back the way it found them. Tests here routinely end
/// with cwd inside a `TempDir` they have just deleted, or with
/// `RUPU_MOCK_PROVIDER_SCRIPT` still set; that was harmless while each file
/// was its own process, but here it would leak into the next test.
pub struct ProcessStateGuard<'a> {
    _lock: tokio::sync::MutexGuard<'a, ()>,
    env: HashMap<OsString, OsString>,
    cwd: PathBuf,
}

impl<'a> ProcessStateGuard<'a> {
    fn new(lock: tokio::sync::MutexGuard<'a, ()>) -> Self {
        // Under the lock, before the snapshot: the isolated home is what
        // every guard restores.
        TestHome::get();
        Self {
            _lock: lock,
            env: std::env::vars_os().collect(),
            cwd: std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR"))),
        }
    }
}

impl Drop for ProcessStateGuard<'_> {
    fn drop(&mut self) {
        for (key, _) in std::env::vars_os() {
            if !self.env.contains_key(&key) {
                std::env::remove_var(&key);
            }
        }
        for (key, value) in &self.env {
            if std::env::var_os(key).as_ref() != Some(value) {
                std::env::set_var(key, value);
            }
        }
        // Not unwrap: a failed restore must not turn into a panic while
        // unwinding from a test's own failure (that aborts the binary).
        let _ = std::env::set_current_dir(&self.cwd);
        if let Err(written) = TestHome::get().check_real_home() {
            if std::thread::panicking() {
                eprintln!("{written}");
            } else {
                panic!("{written}");
            }
        }
    }
}

/// The home this binary runs under, and what the user's real `~/.rupu`
/// (and its `cache/`, where crash logs go) held when it started.
pub struct TestHome {
    home: PathBuf,
    real_rupu: Option<PathBuf>,
    seen: Mutex<RealRupu>,
}

/// The entry names of the real `~/.rupu` and `~/.rupu/cache`. Names, not
/// mtimes: a `rupu` the user has running may rewrite files in place, but a
/// new crash log, run directory or cache file there means a test escaped.
#[derive(Clone, PartialEq)]
struct RealRupu {
    top: BTreeSet<OsString>,
    cache: BTreeSet<OsString>,
}

impl RealRupu {
    fn read(rupu: &Path) -> Self {
        let names = |dir: &Path| -> BTreeSet<OsString> {
            std::fs::read_dir(dir)
                .map(|entries| entries.flatten().map(|e| e.file_name()).collect())
                .unwrap_or_default()
        };
        Self {
            top: names(rupu),
            cache: names(&rupu.join("cache")),
        }
    }
}

impl TestHome {
    /// Installs the isolated home on first use (the first test to take
    /// [`ENV_LOCK`], which holds it, so nothing else reads the env then).
    pub fn get() -> &'static TestHome {
        static HOME: OnceLock<TestHome> = OnceLock::new();
        HOME.get_or_init(|| {
            let real_rupu = dirs::home_dir().map(|home| home.join(".rupu"));
            let home = tempfile::Builder::new()
                .prefix("rupu-serial-home-")
                .tempdir()
                .expect("the serial suite's home")
                .keep();
            std::fs::create_dir_all(home.join(".rupu")).unwrap();
            std::env::set_var("HOME", &home);
            std::env::set_var("RUPU_HOME", home.join(".rupu"));
            let seen = Mutex::new(RealRupu::read(
                real_rupu.as_deref().unwrap_or(Path::new("/nonexistent")),
            ));
            TestHome {
                home,
                real_rupu,
                seen,
            }
        })
    }

    /// The isolated home (what `HOME` is while no test overrides it).
    pub fn path(&self) -> &Path {
        &self.home
    }

    /// The user's real `~/.rupu`, as `HOME` named it when the binary began.
    pub fn real_rupu(&self) -> Option<&Path> {
        self.real_rupu.as_deref()
    }

    /// `Err` naming what appeared in the real `~/.rupu` since the last
    /// check. Reported once: the next check starts from what is there now.
    fn check_real_home(&self) -> Result<(), String> {
        let Some(real) = &self.real_rupu else {
            return Ok(());
        };
        let now = RealRupu::read(real);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let new: Vec<String> = now
            .top
            .difference(&seen.top)
            .map(|n| real.join(n))
            .chain(
                now.cache
                    .difference(&seen.cache)
                    .map(|n| real.join("cache").join(n)),
            )
            .map(|p| p.display().to_string())
            .collect();
        *seen = now;
        if new.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "this test wrote the user's real home (HOME/RUPU_HOME must stay isolated; \
                 a rupu you have running there could also have made these): {new:?}"
            ))
        }
    }
}

/// `rupu_cli::run(args)` as the real binary runs it: on a thread with
/// `main`'s 8 MiB stack and its own multi-thread runtime, the
/// `#[tokio::main]` the binary gives it. A test thread has 2 MiB, and in a
/// debug build the CLI's poll frames alone outgrow that (`rupu_cli::run`'s
/// is ~700 KiB, `cmd::workflow::handle`'s ~600 KiB, and a workflow run adds
/// `run_workflow` → `run_node` on top), so calling it straight from a test
/// overflows the stack. Every test here drives the CLI through this. A panic
/// in the CLI fails the calling test.
pub async fn rupu(args: Vec<String>) -> std::process::ExitCode {
    const MAIN_THREAD_STACK: usize = 8 * 1024 * 1024;
    let (done, outcome) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("rupu-cli".into())
        .stack_size(MAIN_THREAD_STACK)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("the CLI's runtime");
            let exit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(rupu_cli::run(args))
            }));
            let _ = done.send(exit);
        })
        .expect("spawn the CLI's thread");
    match outcome
        .await
        .expect("the CLI's thread ended without a result")
    {
        Ok(exit) => exit,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

mod accounts_sso_e2e;
mod agentiflow_budget;
mod agentiflow_operate;
mod agentiflow_run;
mod approve_resume_run_step;
mod attach_loop_persists;
mod cli_agent;
mod cli_auth;
mod cli_autoflow;
mod cli_config;
mod cli_cp_serve_bind;
mod cli_issues_multi_account;
mod cli_paths;
mod cli_provider_factory;
mod cli_repos;
mod cli_run;
mod cli_run_continue_model;
mod cli_run_fallback;
mod cli_samples;
mod cli_transcript;
mod cli_watch;
mod cli_workflow;
mod coverage_audit_cli;
mod customer_cli;
mod customer_layer;
mod engagement_resume;
mod gate_prompt_out_of_band;
mod home_isolation;
mod host_local;
mod launch_kinds;
mod message_cli;
mod multi_gate_approve;
mod netflow_run;
mod netflow_subprocess_live;
mod netflow_workflow;
mod policy_lock;
mod reject_mode_inheritance;
mod resume_clears_web_marker;
mod resume_recovers_interrupted;
mod resume_system_prompt_suffix;
mod run_from_file;
mod skill_bundle_run;
mod workflow_runs_no_side_effects;

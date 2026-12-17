//! `[runtime]` section of `config.toml` — process-level resource settings.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeConfig {
    /// Soft open-file limit (`RLIMIT_NOFILE`) to raise to at startup, and the
    /// ceiling for automatic growth under fan-out pressure. Unset ⇒ raise to
    /// the hard limit and grow up to the OS per-process maximum. Overridden
    /// by `--max-open-files` / `RUPU_MAX_OPEN_FILES`.
    pub max_open_files: Option<u64>,

    /// Hard ceiling on concurrently-dispatched *local* agent jobs, enforced
    /// process-wide regardless of any larger per-step `max_parallel:` or DAG
    /// `max_concurrency:` a workflow declares. It bounds the memory blast
    /// radius of a wide fan-out or `split:`; the memory watchdog
    /// ([`min_free_memory_mb`]) is the adaptive safety net underneath it.
    /// Unset ⇒ a RAM-derived default of `clamp(total_RAM_GB / 4, 4, 128)`.
    /// Overridden by `RUPU_MAX_CONCURRENT_JOBS`. A value of `0` means no
    /// ceiling (unbounded), never "forbid all work".
    pub max_concurrent_jobs: Option<usize>,

    /// Memory-watchdog headroom: a new local agent job is held until at least
    /// this many MB of system memory is available, so an in-flight allocation
    /// spike cannot drive the machine out of memory. Unset ⇒ a RAM-derived
    /// default of `max(total_RAM * 0.10, 4096 MB)`. Overridden by
    /// `RUPU_MIN_FREE_MEMORY_MB`. A value of `0` disables the watchdog (the
    /// ceiling alone still applies); use it only when memory probing is
    /// unavailable or unwanted.
    pub min_free_memory_mb: Option<u64>,
}

/// `[dispatch]` section of `config.toml` — how many children a run may have
/// running at once (spec W7 §3.4).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DispatchConfig {
    /// Children of one parent run that run at once; more wait for a slot.
    /// Unset ⇒ 8. `0` is read as 1.
    pub max_concurrent_children: Option<usize>,
}

/// `[messaging]` section of `config.toml` — a run's message space (spec
/// F1a §4, FD3).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MessagingConfig {
    /// Size past which a message space's log takes no more messages: a
    /// further send fails to its sender with a `messaging_full` notice.
    /// Unset ⇒ 64. The log is never trimmed.
    pub log_max_mb: Option<u64>,
}

/// `[session]` section of `config.toml` — the warm worker behind a
/// session's turns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    /// Seconds a session worker may sit idle (no queued or running turn)
    /// before it hibernates: it exits and the next send starts a fresh one.
    /// The session stays `idle`, keeps its queue and stays in its message
    /// space. `0` ⇒ never. Unset ⇒ [`SessionConfig::DEFAULT_WORKER_IDLE_TIMEOUT_SECS`].
    /// Sessions in `ask` permission mode never hibernate on their own.
    pub worker_idle_timeout_secs: Option<u64>,
}

impl SessionConfig {
    /// The default `[session].worker_idle_timeout_secs`: 30 minutes.
    pub const DEFAULT_WORKER_IDLE_TIMEOUT_SECS: u64 = 1800;

    /// How long a worker may idle before it hibernates; `None` ⇒ never.
    pub fn worker_idle_timeout(&self) -> Option<std::time::Duration> {
        match self
            .worker_idle_timeout_secs
            .unwrap_or(Self::DEFAULT_WORKER_IDLE_TIMEOUT_SECS)
        {
            0 => None,
            secs => Some(std::time::Duration::from_secs(secs)),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Config;

    #[test]
    fn session_section_parses_with_a_thirty_minute_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.session.worker_idle_timeout_secs, None);
        assert_eq!(
            cfg.session.worker_idle_timeout(),
            Some(std::time::Duration::from_secs(1800))
        );
        let cfg: Config = toml::from_str("[session]\nworker_idle_timeout_secs = 60\n").unwrap();
        assert_eq!(
            cfg.session.worker_idle_timeout(),
            Some(std::time::Duration::from_secs(60))
        );
        let cfg: Config = toml::from_str("[session]\nworker_idle_timeout_secs = 0\n").unwrap();
        assert_eq!(cfg.session.worker_idle_timeout(), None);
        assert!(toml::from_str::<Config>("[session]\nbogus = 1\n").is_err());
    }

    #[test]
    fn messaging_section_parses() {
        let cfg: Config = toml::from_str("[messaging]\nlog_max_mb = 8\n").unwrap();
        assert_eq!(cfg.messaging.log_max_mb, Some(8));
        assert!(toml::from_str::<Config>("[messaging]\nbogus = 1\n").is_err());
    }

    #[test]
    fn dispatch_section_parses() {
        let cfg: Config = toml::from_str("[dispatch]\nmax_concurrent_children = 3\n").unwrap();
        assert_eq!(cfg.dispatch.max_concurrent_children, Some(3));
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.dispatch.max_concurrent_children, None);
    }

    #[test]
    fn runtime_section_defaults_are_unset() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.runtime.max_concurrent_jobs, None);
        assert_eq!(cfg.runtime.min_free_memory_mb, None);
        assert_eq!(cfg.runtime.max_open_files, None);
    }

    #[test]
    fn runtime_section_parses_through_config() {
        let toml = "[runtime]\nmax_concurrent_jobs = 24\nmin_free_memory_mb = 8192\nmax_open_files = 10240\n";
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.runtime.max_concurrent_jobs, Some(24));
        assert_eq!(cfg.runtime.min_free_memory_mb, Some(8192));
        assert_eq!(cfg.runtime.max_open_files, Some(10240));
    }

    #[test]
    fn unknown_runtime_key_is_an_error() {
        assert!(toml::from_str::<Config>("[runtime]\nbogus = 1\n").is_err());
    }
}

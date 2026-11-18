//! Revision-bound replacement of the ordered global SCM routing rules.
//! The legacy append and config writers use the same config sidecar lock.
//! External non-cooperating edits are rechecked, not claimed to be locked.
use super::local_only;
use crate::{
    api::config::require_writable_to,
    config_write::{replace_locked, validate_toml},
    error::{ApiError, ApiResult},
    state::AppState,
};
use axum::{
    extract::{DefaultBodyLimit, Query, State},
    routing::get,
    Json, Router,
};
use rupu_config::ScmRule;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::Path};

pub(crate) const FEATURE: &str = "scm.rules_revision.v1";
const MAX_BYTES: usize = 1024 * 1024;
const MAX_RULES: usize = 256;
const SCHEMA: &str = "rupu.scm.rules.v1";

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/scm/rules/snapshot", get(read).put(write))
        .layer(DefaultBodyLimit::max(MAX_BYTES))
}

#[derive(Debug, Serialize)]
struct Snapshot {
    schema: &'static str,
    revision: String,
    rules: Vec<ScmRule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotQuery {
    host: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleInput {
    owner: Option<String>,
    path: Option<String>,
    account: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceBody {
    expected_revision: String,
    rules: Vec<RuleInput>,
}

fn read_text(path: &Path) -> ApiResult<Option<String>> {
    #[cfg(unix)]
    let opened: std::io::Result<File> = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map(File::from)
    .map_err(Into::into);
    #[cfg(not(unix))]
    let opened = File::open(path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(ApiError::bad_request(
                "Cannot read the global config as a regular file",
            ))
        }
    };
    if !file
        .metadata()
        .map_err(|_| ApiError::internal("Cannot inspect global config"))?
        .is_file()
    {
        return Err(ApiError::bad_request(
            "Global config must be a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| ApiError::internal("Cannot read global config"))?;
    if bytes.len() > MAX_BYTES {
        return Err(ApiError::bad_request("Global config exceeds 1 MiB"));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| ApiError::bad_request("Global config is not UTF-8"))
}
fn config(text: Option<&str>) -> ApiResult<rupu_config::Config> {
    let cfg: rupu_config::Config = toml::from_str(text.unwrap_or("")).map_err(|_| {
        ApiError::bad_request("Global config is invalid; repair it before changing routing rules")
    })?;
    cfg.validate().map_err(|_| {
        ApiError::bad_request(
            "Global config validation failed; repair it before changing routing rules",
        )
    })?;
    Ok(cfg)
}
fn revision(path: &Path, text: Option<&str>) -> String {
    let mut hash = Sha256::new();
    hash.update(FEATURE.as_bytes());
    // Length-delimited serialization binds exact owner and absence as well as bytes.
    let owner = path.as_os_str().as_encoded_bytes();
    hash.update((owner.len() as u64).to_be_bytes());
    hash.update(owner);
    hash.update([u8::from(text.is_some())]);
    if let Some(text) = text {
        hash.update(text.as_bytes());
    }
    format!("sha256:{:x}", hash.finalize())
}
fn snapshot(path: &Path, text: Option<&str>) -> ApiResult<Snapshot> {
    let cfg = config(text)?;
    if cfg.scm.rules.len() > MAX_RULES {
        return Err(ApiError::bad_request(
            "More than 256 routing rules; use configuration editing",
        ));
    }
    Ok(Snapshot {
        schema: SCHEMA,
        revision: revision(path, text),
        rules: cfg.scm.rules,
    })
}
async fn read(
    State(s): State<AppState>,
    Query(q): Query<SnapshotQuery>,
) -> ApiResult<Json<Snapshot>> {
    local_only(q.host.as_deref(), "reading SCM routing snapshot")?;
    tokio::task::spawn_blocking(move || {
        let path = s.global_dir.join("config.toml");
        snapshot(&path, read_text(&path)?.as_deref()).map(Json)
    })
    .await
    .map_err(|_| ApiError::internal("Routing snapshot read failed"))?
}
async fn write(
    State(s): State<AppState>,
    Query(q): Query<SnapshotQuery>,
    Json(body): Json<ReplaceBody>,
) -> ApiResult<Json<Snapshot>> {
    local_only(q.host.as_deref(), "replacing SCM routing rules")?;
    require_writable_to(&s, "replacing SCM routing rules")?;
    let state = s.clone();
    let result =
        tokio::task::spawn_blocking(move || replace(&state.global_dir.join("config.toml"), body))
            .await
            .map_err(|_| {
                ApiError::internal(
                    "Routing rule write outcome is unconfirmed; read state before retrying",
                )
            })??;
    s.reload_config();
    Ok(Json(result))
}
// Same sidecar inode as legacy append/config writes, but do not wait forever
// on a busy writer or truncate a pre-existing lock file before taking its lock.
fn try_lock(path: &Path) -> ApiResult<File> {
    let lock_path = path.with_extension("lock");
    #[cfg(unix)]
    let opened: std::io::Result<File> = rustix::fs::open(
        &lock_path,
        rustix::fs::OFlags::WRONLY
            | rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .map(File::from)
    .map_err(Into::into);
    #[cfg(not(unix))]
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path);
    let file = opened
        .map_err(|_| ApiError::bad_request("Configuration lock must be a writable regular file"))?;
    if !file
        .metadata()
        .map_err(|_| ApiError::internal("Cannot inspect config lock"))?
        .is_file()
    {
        return Err(ApiError::bad_request(
            "Configuration lock must be a regular file",
        ));
    }
    fs2::FileExt::try_lock_exclusive(&file)
        .map_err(|_| ApiError::conflict("Global configuration is busy; reload before retrying"))?;
    Ok(file)
}

fn replace(path: &Path, body: ReplaceBody) -> ApiResult<Snapshot> {
    if body.expected_revision.len() != 71
        || !body.expected_revision.starts_with("sha256:")
        || !body.expected_revision[7..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ApiError::bad_request(
            "expected_revision must be the revision returned by this routing snapshot",
        ));
    }
    if body.rules.len() > MAX_RULES {
        return Err(ApiError::bad_request(
            "At most 256 routing rules are supported",
        ));
    }
    let _lock = try_lock(path)?;
    let before = read_text(path)?;
    if revision(path, before.as_deref()) != body.expected_revision {
        return Err(ApiError::conflict(
            "Global configuration changed; reload and review routing rules",
        ));
    }
    let cfg = config(before.as_deref())?;
    let accounts: std::collections::BTreeSet<_> = rupu_runtime::account_status::scm_accounts(&cfg)
        .into_iter()
        .map(|a| a.account)
        .collect();
    let mut rules = toml_edit::ArrayOfTables::new();
    for input in body.rules {
        let selector = match (&input.owner, &input.path) {
            (Some(value), None) | (None, Some(value)) => value,
            _ => {
                return Err(ApiError::bad_request(
                    "Each rule needs exactly one owner or path",
                ))
            }
        };
        if selector.trim().is_empty()
            || selector.len() > 4096
            || selector.chars().any(char::is_control)
            || input.account.trim().is_empty()
            || input.account.len() > 256
            || input.account.chars().any(char::is_control)
        {
            return Err(ApiError::bad_request(
                "Rule pattern or account is empty, too long or contains control characters",
            ));
        }
        if !accounts.contains(&input.account) {
            return Err(ApiError::bad_request(
                "A routing rule selects an unknown SCM account; configure the account first",
            ));
        }
        let mut rule = toml_edit::Table::new();
        if let Some(owner) = input.owner {
            rule["owner"] = toml_edit::value(owner);
        }
        if let Some(path) = input.path {
            rule["path"] = toml_edit::value(path);
        }
        rule["account"] = toml_edit::value(input.account);
        rules.push(rule);
    }
    let mut doc: toml_edit::DocumentMut =
        before.as_deref().unwrap_or("").parse().map_err(|_| {
            ApiError::bad_request("Global config cannot be edited without changing its structure")
        })?;
    if doc.get("scm").is_none() {
        doc["scm"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let scm = doc
        .get_mut("scm")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| ApiError::bad_request("SCM config is not an editable table"))?;
    if rules.is_empty() {
        scm.remove("rules");
    } else {
        scm.insert("rules", toml_edit::Item::ArrayOfTables(rules));
    }
    let candidate = doc.to_string();
    if candidate.len() > MAX_BYTES {
        return Err(ApiError::bad_request("Updated config exceeds 1 MiB"));
    }
    validate_toml(&candidate)
        .map_err(|_| ApiError::bad_request("Updated global config failed validation"))?;
    // Observe edits from writers that do not participate in the advisory lock.
    if read_text(path)? != before {
        return Err(ApiError::conflict(
            "Global config changed during review; reload",
        ));
    }
    // Receipt comes from committed bytes under the lock, never an unlocked reread.
    let receipt = snapshot(path, Some(&candidate))?;
    replace_locked(path, &candidate).map_err(|_| {
        ApiError::internal("Routing write outcome is unconfirmed; read state before retrying")
    })?;
    Ok(receipt)
}

#[cfg(test)]
mod tests;

//! Bounded, read-only coverage observations. A page is a captured projection,
//! never an assertion that the underlying append-only history is complete.
mod capture;
#[cfg(test)]
mod tests;

use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
};
use axum::{
    extract::{Path, Query, State},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

pub(crate) const FEATURE: &str = "coverage.observation.v1";
const PAGE_BYTES: usize = 768 * 1024;
const CACHE_BYTES: usize = 64 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(600);
const SECTIONS: &[&str] = &[
    "overview",
    "assertions",
    "files",
    "findings",
    "concerns",
    "audit",
    "runs",
    "gaps",
    "agreement",
];

#[derive(Deserialize)]
pub(crate) struct Request {
    ws_id: String,
    host: Option<String>,
    section: String,
    #[serde(default)]
    q: String,
    limit: Option<usize>,
    cursor: Option<String>,
    snapshot: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Owner {
    global: PathBuf,
    workspace: PathBuf,
    ws_id: String,
    target: String,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Cursor {
    snapshot: String,
    owner: Owner,
    section: String,
    query: String,
    limit: usize,
    offset: usize,
}
#[derive(Clone, Default, Serialize)]
struct Evidence {
    source_complete: bool,
    reasons: Vec<String>,
    scanned_bytes: u64,
    scope: &'static str,
}
impl Evidence {
    fn partial(&mut self, reason: &str) {
        self.source_complete = false;
        if !self.reasons.iter().any(|r| r == reason) {
            self.reasons.push(reason.into());
        }
    }
}
struct Snapshot {
    id: String,
    owner: Owner,
    created: Instant,
    query: String,
    stamps: Vec<capture::Stamp>,
    sections: BTreeMap<String, Vec<Value>>,
    evidence: Evidence,
    bytes: usize,
}
struct Cache {
    entries: VecDeque<Snapshot>,
    secret: [u8; 32],
}
fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut secret = [0; 32];
        secret[..16].copy_from_slice(&ulid::Ulid::new().to_bytes());
        secret[16..].copy_from_slice(&ulid::Ulid::new().to_bytes());
        Mutex::new(Cache {
            entries: VecDeque::new(),
            secret,
        })
    })
}
fn stale() -> ApiError {
    ApiError::conflict(
        "coverage_snapshot_expired: source changed or observation expired; refresh without cursor",
    )
}
fn token(cursor: &Cursor, key: &[u8]) -> ApiResult<String> {
    let bytes = serde_json::to_vec(cursor).map_err(|e| ApiError::internal(e.to_string()))?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key).map_err(|e| ApiError::internal(e.to_string()))?;
    mac.update(&bytes);
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&bytes),
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    ))
}
fn decode(value: &str, key: &[u8]) -> ApiResult<Cursor> {
    if value.len() > 8192 {
        return Err(ApiError::bad_request("invalid coverage cursor"));
    }
    let (body, signature) = value
        .split_once('.')
        .ok_or_else(|| ApiError::bad_request("invalid coverage cursor"))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|_| ApiError::bad_request("invalid coverage cursor"))?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| ApiError::bad_request("invalid coverage cursor"))?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key).map_err(|e| ApiError::internal(e.to_string()))?;
    mac.update(&bytes);
    mac.verify_slice(&signature)
        .map_err(|_| ApiError::bad_request("invalid coverage cursor"))?;
    serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid coverage cursor"))
}

pub(crate) async fn get(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(request): Query<Request>,
) -> ApiResult<Json<Value>> {
    super::super::local_only::LocalOnlyQuery {
        host: request.host.clone(),
    }
    .require_local("coverage observations")?;
    if !SECTIONS.contains(&request.section.as_str())
        || request.q.len() > 256
        || request.q.chars().any(char::is_control)
        || target.is_empty()
        || target.len() > 160
        || !target
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || v == b'-' || v == b'_')
    {
        return Err(ApiError::bad_request(
            "invalid coverage observation target, section or query",
        ));
    }
    let limit = request.limit.unwrap_or(40);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::bad_request(
            "coverage page limit must be 1 to 100",
        ));
    }
    // A disconnected client cannot multiply bounded capture memory without
    // limit. Only two blocking observations run concurrently for this process.
    static READERS: OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let permit = READERS
        .get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)))
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("coverage reader unavailable"))?;
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let workspace = super::store(&state)
            .load(&request.ws_id)
            .map_err(|e| ApiError::internal(e.to_string()))?
            .ok_or_else(|| ApiError::not_found("registered coverage workspace not found"))?;
        let owner = Owner {
            global: state.global_dir.clone(),
            workspace: PathBuf::from(workspace.path),
            ws_id: request.ws_id.clone(),
            target,
        };
        read(owner, request, limit)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map(Json);
    result
}

fn read(owner: Owner, request: Request, limit: usize) -> ApiResult<Value> {
    let cursor = if let Some(value) = &request.cursor {
        let cache = cache()
            .lock()
            .map_err(|_| ApiError::internal("coverage cache unavailable"))?;
        let cursor = decode(value, &cache.secret)?;
        if cursor.owner != owner
            || cursor.section != request.section
            || cursor.query != request.q
            || cursor.limit != limit
            || request
                .snapshot
                .as_ref()
                .is_some_and(|s| s != &cursor.snapshot)
        {
            return Err(ApiError::bad_request(
                "coverage cursor does not match owner, section, query or page size",
            ));
        }
        Some(cursor)
    } else {
        None
    };
    let requested = cursor
        .as_ref()
        .map(|c| c.snapshot.clone())
        .or(request.snapshot.clone());
    let snapshot_id = if let Some(id) = requested {
        id
    } else {
        let captured = capture::capture(owner.clone(), &request.q)?;
        let id = captured.id.clone();
        let mut cache = cache()
            .lock()
            .map_err(|_| ApiError::internal("coverage cache unavailable"))?;
        cache.entries.retain(|s| s.created.elapsed() < TTL);
        while cache.entries.len() >= 8
            || cache.entries.iter().map(|s| s.bytes).sum::<usize>() + captured.bytes > CACHE_BYTES
        {
            cache.entries.pop_front();
        }
        cache.entries.push_back(captured);
        id
    };
    let cache = cache()
        .lock()
        .map_err(|_| ApiError::internal("coverage cache unavailable"))?;
    let snapshot = cache
        .entries
        .iter()
        .find(|s| s.id == snapshot_id && s.owner == owner && s.created.elapsed() < TTL)
        .ok_or_else(stale)?;
    if snapshot.query != request.q {
        return Err(ApiError::bad_request(
            "coverage snapshot query changed; start a new observation",
        ));
    }
    for stamp in &snapshot.stamps {
        stamp.validate()?;
    }
    let query = request.q.to_lowercase();
    let rows = snapshot
        .sections
        .get(&request.section)
        .ok_or_else(|| ApiError::bad_request("unknown coverage section"))?;
    let matches: Vec<&Value> = rows
        .iter()
        .filter(|v| request.section == "overview" || query.is_empty() || searchable(v, &query))
        .collect();
    let offset = cursor.map_or(0, |c| c.offset);
    if offset > matches.len() {
        return Err(ApiError::bad_request(
            "coverage cursor offset exceeds captured rows",
        ));
    }
    let mut selected = Vec::new();
    let mut bytes = 0;
    for row in matches.iter().skip(offset).take(limit) {
        let size = serde_json::to_vec(row)
            .map_err(|e| ApiError::internal(e.to_string()))?
            .len();
        if bytes + size > PAGE_BYTES {
            break;
        }
        bytes += size;
        selected.push(*row);
    }
    let next = offset + selected.len();
    let next_cursor = if next < matches.len() {
        Some(token(
            &Cursor {
                snapshot: snapshot.id.clone(),
                owner: owner.clone(),
                section: request.section.clone(),
                query: request.q.clone(),
                limit,
                offset: next,
            },
            &cache.secret,
        )?)
    } else {
        None
    };
    Ok(
        json!({"kind":"coverage_observation","version":1,"owner_host_id":"local","ws_id":owner.ws_id,"target_id":owner.target,
        "section":request.section,"query":request.q,"snapshot":snapshot.id,"offset":offset,"rows":selected,
        "next_cursor":next_cursor,"matching_rows":matches.len(),"evidence":snapshot.evidence}),
    )
}
fn searchable(value: &Value, query: &str) -> bool {
    match value {
        Value::String(v) => v.to_lowercase().contains(query),
        Value::Array(v) => v.iter().any(|v| searchable(v, query)),
        Value::Object(v) => v.values().any(|v| searchable(v, query)),
        _ => false,
    }
}

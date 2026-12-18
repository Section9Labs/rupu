#[path = "session_orchestration.rs"]
mod orchestration;
#[path = "session_runtime_observation.rs"]
pub(super) mod runtime_observation;

use crate::api::host_fanout::{fan_out_sessions, sort_values_newest_first};
use crate::{
    error::{ApiError, ApiResult},
    host::connector::HostConnectorError,
    state::AppState,
};
use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use rupu_runtime::services::session_compaction as compaction;
use serde::{Deserialize, Serialize};

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(super::session_commands::routes())
        .merge(super::session_context::routes())
        .merge(super::session_mcp::routes())
        .merge(super::mcp_servers::routes())
        .merge(orchestration::routes())
        .merge(super::session_workflows::routes())
        .merge(super::session_capabilities::routes())
        .route("/api/sessions", get(list_sessions))
        .route("/api/sessions/:id", get(get_session).delete(delete_session))
        .route(
            "/api/sessions/:id/usage-timeline",
            get(get_session_usage_timeline),
        )
        .route("/api/sessions/:id/runs", get(get_session_runs))
        .route("/api/sessions/:id/send", post(send_session))
        .route(
            "/api/sessions/:id/settings",
            get(get_settings).put(put_settings),
        )
        .route("/api/sessions/:id/archive", post(archive_session))
        .route("/api/sessions/:id/restore", post(restore_session))
        .route("/api/sessions/:id/stop", post(stop_session))
        .route("/api/sessions/:id/hibernate", post(hibernate_session))
        .route("/api/sessions/:id/compact", post(compact_session))
}

/// Minimal projection of the on-disk `session.json`. All fields are
/// `#[serde(default)]` so that unknown / missing fields don't cause
/// parse failures as the schema evolves. The `message_history` field
/// is deliberately excluded — it can be very large.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionDto {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    agent_name: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    provider_name: String,
    /// Accepts whatever enum variant the serialiser produces. Local read
    /// projections may report a proven orphan as failed; runtime_observation
    /// retains its original recorded status and exact active-run identity.
    #[serde(default)]
    status: serde_json::Value,
    #[serde(default)]
    total_turns: u32,
    #[serde(default)]
    total_tokens_in: u64,
    #[serde(default)]
    total_tokens_out: u64,
    #[serde(default)]
    total_tokens_cached: u64,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archived_at: Option<String>,
    #[serde(default)]
    active_run_id: Option<String>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    workspace_id: String,
    /// The session's permission mode (`session.json`'s `permission_mode`);
    /// the web hides Hibernate for an `ask` session, which the server refuses.
    /// Absent when the record has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permission_mode: Option<String>,
    /// Stored crew/role codename; absent on legacy sessions (derived on read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codename: Option<String>,
    /// The customer the session's directory was assigned to as of its latest
    /// turn (`session.json`'s `customer`), tri-state
    /// ([`crate::customers::RecordedField`]). Not serialized from here: the
    /// scan writes the attributed `customer` + `customer_derived` (`null` =
    /// no customer, so a coordinator can tell "no customer" from a peer too
    /// old to report one), or neither when the attribution can't be read.
    #[serde(
        default,
        deserialize_with = "rupu_transcript::recorded::deserialize",
        skip_serializing
    )]
    customer: crate::customers::RecordedField,
    /// The recorded turns — read for [`session_usage`], never serialized
    /// (`/api/sessions/:id/runs` serves the turns). Parsed leniently: an unexpected shape reads as no
    /// turns, never as a session that fails to load.
    #[serde(default, skip_serializing, deserialize_with = "lenient_runs")]
    runs: Vec<SessionRunEntry>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    runtime_observation: Option<runtime_observation::Observation>,
}

impl SessionDto {
    fn observe_runtime(&mut self, dir: &std::path::Path, text: &str) {
        if self.status != "running" || self.active_run_id.is_none() {
            return;
        }
        if let Some(observation) = runtime_observation::observe(dir, text) {
            self.status = serde_json::json!("failed");
            self.active_run_id = None;
            self.last_error = Some(runtime_observation::EXITED.into());
            self.runtime_observation = Some(observation);
        }
    }
    /// The session's status when it is a plain word (`running`, `stopped`, …).
    pub(crate) fn status_word(&self) -> String {
        match &self.status {
            serde_json::Value::String(s) => s.to_lowercase(),
            other => other.to_string().to_lowercase(),
        }
    }

    pub(crate) fn active_run_id(&self) -> Option<&str> {
        self.active_run_id.as_deref().filter(|r| !r.is_empty())
    }

    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// The recorded turns, oldest first: `(run_id, transcript_path)`.
    pub(crate) fn turns(&self) -> Vec<(String, Option<String>)> {
        self.runs
            .iter()
            .map(|r| (r.run_id.clone(), r.transcript_path.clone()))
            .collect()
    }
}

/// `runs` as recorded turns, or none when it has any other shape — usage
/// accounting must never turn a readable session into a parse error.
fn lenient_runs<'de, D>(d: D) -> Result<Vec<SessionRunEntry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_default())
}

/// Try to load and parse `session.json` inside `dir`.
///
/// Returns:
/// - `Ok(None)`  — file does not exist (caller should treat as 404)
/// - `Ok(Some)`  — file exists and parsed successfully
/// - `Err(_)`    — file exists but could not be read or parsed (→ 500)
pub(crate) fn load_session_file(dir: &std::path::Path) -> Result<Option<SessionDto>, ApiError> {
    load_session_file_with_observation(dir, false)
}

// Mutation eligibility continues to use the recorded state. Observation is an
// explicitly selected read projection, never authority to enable a mutation.
fn load_session_file_with_observation(
    dir: &std::path::Path,
    observe: bool,
) -> Result<Option<SessionDto>, ApiError> {
    let path = dir.join("session.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "failed to read {}: {e}",
                path.display()
            )));
        }
    };
    match serde_json::from_str::<SessionDto>(&text) {
        Ok(mut dto) => {
            if observe {
                dto.observe_runtime(dir, &text);
            }
            Ok(Some(dto))
        }
        Err(e) => Err(ApiError::internal(format!(
            "failed to parse {}: {e}",
            path.display()
        ))),
    }
}

/// Price a remote session-detail body locally, but only when the transport
/// did not already price it.
///
/// An HTTP remote's `/api/sessions/:id` returns `usage` computed with *its*
/// pricing config, and we do not second-guess that. The SSH connector
/// deliberately carries no pricing at all (see `SshHostConnector::new`), so
/// its body arrives without `usage` and is priced here from the token counts
/// the remote reported — the same computation, and the same
/// [`PricingConfig`], the local branch uses.
///
/// [`PricingConfig`]: rupu_config::PricingConfig
fn ensure_usage_block(detail: &mut serde_json::Value, pricing: &rupu_config::PricingConfig) {
    let Some(map) = detail.as_object_mut() else {
        return;
    };
    if map.contains_key("usage") {
        return;
    }
    let dto: SessionDto = match serde_json::from_value(serde_json::Value::Object(map.clone())) {
        Ok(d) => d,
        // Every SessionDto field is `#[serde(default)]`, so this only fires
        // on a body that isn't an object at all — nothing to price.
        Err(_) => return,
    };
    // The remote's transcripts are not on this machine: price the token
    // totals it reported. A session with a customer is priced by THAT PEER's
    // customer layer, which this coordinator does not have: the global
    // rates here may be wrong, and the body says so.
    let mut usage = session_usage_from_totals(&dto, pricing);
    if map
        .get("customer")
        .and_then(|c| c.as_str())
        .is_some_and(|c| !c.is_empty())
    {
        usage.pricing_error = Some(PEER_CUSTOMER_PRICING.to_string());
    }
    if let Ok(u) = serde_json::to_value(usage) {
        map.insert("usage".to_string(), u);
    }
}

/// `pricing_error` on a remote session priced here at the coordinator's
/// global rates although it has a customer (its peer's pricing for that
/// customer isn't available here).
const PEER_CUSTOMER_PRICING: &str = "the peer's customer pricing isn't available here";

/// Try to load and parse `session.json` inside `dir` for list scanning.
/// Returns `None` when the file is absent or fails to parse (with a warning).
fn try_load_session(dir: &std::path::Path) -> Option<SessionDto> {
    let path = dir.join("session.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "skipping unreadable session.json");
            return None;
        }
    };
    match serde_json::from_str::<SessionDto>(&text) {
        Ok(mut dto) => {
            dto.observe_runtime(dir, &text);
            Some(dto)
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "skipping unparseable session.json");
            None
        }
    }
}

/// A local session's recorded turns as labelled transcript paths (label =
/// the turn's run id): each turn's own transcript plus its recursive
/// dispatch sub-runs, for every turn whose transcript exists. The turns
/// whose transcript is gone are returned separately.
fn session_turn_transcripts<'a>(
    runs: &'a [SessionRunEntry],
    run_store: &rupu_orchestrator::runs::RunStore,
) -> (Vec<(String, std::path::PathBuf)>, Vec<&'a SessionRunEntry>) {
    let mut labeled = Vec::new();
    let mut missing = Vec::new();
    for r in runs {
        match r.transcript_path.as_deref().filter(|t| !t.is_empty()) {
            Some(tp) if std::path::Path::new(tp).is_file() => {
                labeled.extend(crate::usage_sources::with_dispatch_children(
                    run_store,
                    &r.run_id,
                    std::path::Path::new(tp),
                ))
            }
            _ => missing.push(r),
        }
    }
    (labeled, missing)
}

use crate::customers::PriceKey;

/// The [`PriceKey`] of one turn of `dto` (`transcript` = its own transcript;
/// `None` for a turn whose transcript is gone, or the session's own
/// totals): what the turn's `RunStart` recorded; for a legacy one, the
/// session's customer, else the workspace's current assignment — the rule
/// the agent-run rows and rollups use. `fail_closed`: an unreadable
/// assignment is an error; otherwise the turn is `Unknown`.
fn turn_price_key(
    lookup: &mut crate::customers::CustomerLookup,
    dto: &SessionDto,
    transcript: Option<&std::path::Path>,
    fail_closed: bool,
) -> Result<PriceKey, ApiError> {
    use crate::customers::Recorded;
    let head = transcript
        .map(crate::usage_sources::head_of)
        .unwrap_or_default();
    let (field, _) = crate::customers::session_turn_customer(&head.customer, &dto.customer);
    let ws = if head.workspace_id.is_empty() {
        dto.workspace_id.as_str()
    } else {
        head.workspace_id.as_str()
    };
    let recorded = Recorded::of(&field);
    if recorded.is_legacy() && ws.is_empty() {
        return Ok(PriceKey::Customer(None));
    }
    if fail_closed {
        Ok(PriceKey::Customer(lookup.attribute(recorded, ws)?.slug))
    } else {
        Ok(lookup
            .attribute_for_listing(recorded, ws)
            .map_or(PriceKey::Unknown, |w| PriceKey::Customer(w.slug)))
    }
}

/// Token + cost summary for a local session: the live fold of every turn's
/// transcript plus its dispatch sub-runs ([`crate::usage::transcripts_usage`]),
/// so a turn still in flight counts as it streams — `session.json`'s own
/// totals only move when a turn ends. Each turn is priced at ITS OWN
/// attribution (`key_of`, see [`turn_price_key`]) — not the session's latest
/// customer — the same rule the rollups use. A turn whose transcript is gone
/// (e.g. archived) contributes the totals recorded for that turn, priced at
/// the session's model; a session with no recorded turns at all falls back
/// to [`session_usage_from_totals`]. `runs` stays 1 (one session). Work priced
/// at the global rates for an unknown customer, or a customer whose layer
/// does not resolve, carries `pricing_error`.
fn session_usage(
    dto: &SessionDto,
    run_store: &rupu_orchestrator::runs::RunStore,
    prices: &mut dyn crate::customers::PriceBook,
    key_of: &mut dyn FnMut(Option<&std::path::Path>) -> Result<PriceKey, ApiError>,
) -> Result<crate::usage::UsageSummary, ApiError> {
    fn priced(
        prices: &mut dyn crate::customers::PriceBook,
        key: &PriceKey,
        f: impl FnOnce(&rupu_config::PricingConfig) -> crate::usage::UsageSummary,
    ) -> crate::usage::UsageSummary {
        let mut u = f(prices.pricing_for(key.slug()));
        u.pricing_error = key.pricing_error(prices);
        u
    }
    if dto.runs.is_empty() {
        let key = key_of(None)?;
        return Ok(priced(prices, &key, |p| session_usage_from_totals(dto, p)));
    }
    type Group = (
        Vec<(String, std::path::PathBuf)>,
        Vec<rupu_transcript::UsageRow>,
    );
    let mut groups: std::collections::BTreeMap<PriceKey, Group> = Default::default();
    for r in &dto.runs {
        match r.transcript_path.as_deref().filter(|t| !t.is_empty()) {
            Some(tp) if std::path::Path::new(tp).is_file() => {
                let tp = std::path::Path::new(tp);
                let key = key_of(Some(tp))?;
                groups.entry(key).or_default().0.extend(
                    crate::usage_sources::with_dispatch_children(run_store, &r.run_id, tp),
                );
            }
            _ if r.total_tokens_in + r.total_tokens_out + r.total_tokens_cached > 0 => {
                let key = key_of(None)?;
                let row = rupu_transcript::UsageRow {
                    provider: dto.provider_name.clone(),
                    model: dto.model.clone(),
                    agent: dto.agent_name.clone(),
                    input_tokens: r.total_tokens_in,
                    output_tokens: r.total_tokens_out,
                    cached_tokens: r.total_tokens_cached,
                    runs: 1,
                    ..rupu_transcript::UsageRow::default()
                };
                // The turn's totals are priced as of its start.
                let at = spent_at(r.started_at.as_deref(), dto);
                let row = rupu_orchestrator::usage_summary::dated_totals(row, at);
                groups.entry(key).or_default().1.push(row);
            }
            _ => {}
        }
    }
    let mut summaries = Vec::with_capacity(groups.len());
    for (key, (labeled, missing)) in groups {
        let u = crate::usage::transcripts_usage(&labeled);
        let mut rows = u.rows.clone();
        rows.extend(missing);
        let mut summary = priced(prices, &key, |p| crate::usage::summarize(&rows, p));
        summary.partial = u.partial;
        summaries.push(summary);
    }
    let mut summary = crate::usage::rollup(summaries.into_iter());
    summary.runs = 1;
    Ok(summary)
}

/// When recorded session totals were spent, for dated pricing: `at` (a
/// turn's start, RFC 3339), else the session's last update, else now.
fn spent_at(at: Option<&str>, dto: &SessionDto) -> chrono::DateTime<chrono::Utc> {
    [at, Some(dto.updated_at.as_str())]
        .into_iter()
        .flatten()
        .find_map(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map_or_else(chrono::Utc::now, |t| t.with_timezone(&chrono::Utc))
}

/// Token + cost summary from a session's own token totals, priced at its
/// model: a remote session (its transcripts are not here) or one with no
/// recorded turns. Those totals carry no per-call time, so they are priced
/// as of the session's last update ([`spent_at`]).
fn session_usage_from_totals(
    dto: &SessionDto,
    pricing: &rupu_config::PricingConfig,
) -> crate::usage::UsageSummary {
    let total_tokens = dto.total_tokens_in + dto.total_tokens_out;
    // Stored totals carry no per-call sizes: the largest recorded turn
    // bounds them (else the session total), so on a model with a
    // long-context tier the cost is partial when a call could have crossed
    // its boundary.
    let largest_turn = dto
        .runs
        .iter()
        .map(|r| r.total_tokens_in)
        .max()
        .unwrap_or(dto.total_tokens_in);
    let on = spent_at(None, dto).date_naive();
    let price = rupu_config::pricing::lookup_at(
        pricing,
        &dto.provider_name,
        &dto.model,
        &dto.agent_name,
        on,
    );
    let cost = price.map(|p| {
        p.cost_bucket(&rupu_config::TieredBucket {
            all: rupu_config::CallTokens {
                input: dto.total_tokens_in,
                output: dto.total_tokens_out,
                cached: dto.total_tokens_cached,
                // A session's own totals carry no cache-write count.
                ..Default::default()
            },
            max_call_input: Some(largest_turn),
            ..Default::default()
        })
    });
    let cost_usd = cost.map(|c| c.usd);
    crate::usage::UsageSummary {
        input_tokens: dto.total_tokens_in,
        output_tokens: dto.total_tokens_out,
        cached_tokens: dto.total_tokens_cached,
        // A session's own totals carry no cache-write count.
        cache_write_tokens: 0,
        total_tokens,
        priced: cost.is_some_and(|c| !c.partial),
        cost_usd,
        runs: 1,
        partial: false,
        pricing_error: None,
    }
}

/// Which sessions a scan keeps.
#[derive(Clone, Copy)]
pub(crate) struct SessionScan<'a> {
    /// `Some(w)` → only sessions whose `workspace_id == w`.
    pub(crate) workspace: Option<&'a str>,
    /// `true` (a customer filter, a count or a rollup) → an assignment that
    /// cannot be read fails the scan; `false` (an unfiltered list) → that
    /// session carries no customer keys (one warning per workspace).
    pub(crate) fail_closed: bool,
}

/// A session's customer: the one `session.json` recorded (a slug, or `null`
/// = none), else — a session that predates customers — its workspace's
/// CURRENT assignment (`derived`). An assignment that cannot be read is an
/// error when `fail_closed`, else `None` (the customer can't be known).
fn session_customer(
    lookup: &mut crate::customers::CustomerLookup,
    dto: &SessionDto,
    fail_closed: bool,
) -> Result<Option<crate::customers::Attribution>, ApiError> {
    let recorded = crate::customers::Recorded::of(&dto.customer);
    if recorded.is_legacy() && dto.workspace_id.is_empty() {
        return Ok(Some(crate::customers::Attribution {
            slug: None,
            derived: false,
        }));
    }
    if fail_closed {
        lookup.attribute(recorded, &dto.workspace_id).map(Some)
    } else {
        Ok(lookup.attribute_for_listing(recorded, &dto.workspace_id))
    }
}

/// A session a scan found, attributed to its customer (`who`; `None` when
/// the attribution can't be read and the scan is not fail-closed).
struct ScannedSession {
    dto: SessionDto,
    scope: String,
    who: Option<crate::customers::Attribution>,
}

impl ScannedSession {
    /// Its list row: `scope`, `usage` when priced, `customer` +
    /// `customer_derived` when known, and its codename. `None` (logged)
    /// when the session doesn't serialize.
    fn row(&self, usage: Option<&crate::usage::UsageSummary>) -> Option<serde_json::Value> {
        let mut val = match serde_json::to_value(&self.dto) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    session_id = %self.dto.session_id,
                    error = %e,
                    "failed to serialize session dto; skipping"
                );
                return None;
            }
        };
        if let serde_json::Value::Object(ref mut map) = val {
            map.insert(
                "scope".to_string(),
                serde_json::Value::String(self.scope.clone()),
            );
            if let Some(Ok(u)) = usage.map(serde_json::to_value) {
                map.insert("usage".to_string(), u);
            }
            if let Some(who) = &self.who {
                map.insert("customer".to_string(), serde_json::json!(who.slug));
                map.insert(
                    "customer_derived".to_string(),
                    serde_json::json!(who.derived),
                );
            }
        }
        crate::codename::inject_codename(
            &mut val,
            &self.dto.session_id,
            Some(&self.dto.agent_name),
        );
        Some(val)
    }
}

/// Scan `<root>` for `<id>/session.json` entries, each attributed to its
/// customer and given `scope`, onto `out`.
fn scan_session_dir(
    root: &std::path::Path,
    scope: &str,
    scan: SessionScan<'_>,
    lookup: &mut crate::customers::CustomerLookup,
    out: &mut Vec<ScannedSession>,
) -> Result<(), ApiError> {
    if !root.is_dir() {
        return Ok(());
    }
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(dir = %root.display(), error = %e, "failed to read session directory");
            return Ok(());
        }
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(dto) = try_load_session(&dir) else {
            continue;
        };
        if scan.workspace.is_some_and(|w| dto.workspace_id != w) {
            continue;
        }
        let who = session_customer(lookup, &dto, scan.fail_closed)?;
        out.push(ScannedSession {
            dto,
            scope: scope.to_string(),
            who,
        });
    }
    Ok(())
}

/// Every local session, active then archived, attributed. Blocking IO.
fn scan_sessions(
    global_dir: &std::path::Path,
    scan: SessionScan<'_>,
) -> Result<Vec<ScannedSession>, ApiError> {
    let mut lookup =
        crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(global_dir));
    let mut sessions = Vec::new();
    for (dir, scope) in [("sessions", "active"), ("sessions-archive", "archived")] {
        scan_session_dir(
            &global_dir.join(dir),
            scope,
            scan,
            &mut lookup,
            &mut sessions,
        )?;
    }
    Ok(sessions)
}

/// Every local session's row, without `usage` (no transcript is folded),
/// each with an injected `"scope"` (`"active"` or `"archived"`) and its
/// customer: for callers that count sessions or list them unpriced.
/// Blocking IO — call from `spawn_blocking`.
pub(crate) fn collect_sessions_with(
    global_dir: &std::path::Path,
    scan: SessionScan<'_>,
) -> Result<Vec<serde_json::Value>, ApiError> {
    Ok(scan_sessions(global_dir, scan)?
        .iter()
        .filter_map(|ss| ss.row(None))
        .collect())
}

/// [`collect_sessions_with`] for a list: the rows, unpriced, and the
/// sessions behind them, to price the rows that land on the returned page
/// ([`UnpricedSessions::price_page`]) — pricing folds every turn's
/// transcript. Blocking IO — call from `spawn_blocking`.
pub(crate) fn collect_unpriced_sessions(
    global_dir: &std::path::Path,
    scan: SessionScan<'_>,
) -> Result<(Vec<serde_json::Value>, UnpricedSessions), ApiError> {
    let mut rows = Vec::new();
    let mut sessions = std::collections::HashMap::new();
    for ss in scan_sessions(global_dir, scan)? {
        if let Some(row) = ss.row(None) {
            rows.push(row);
            sessions.insert((ss.scope.clone(), ss.dto.session_id.clone()), ss);
        }
    }
    Ok((
        rows,
        UnpricedSessions {
            sessions,
            fail_closed: scan.fail_closed,
        },
    ))
}

/// Local sessions a list holds unpriced, by `(scope, session_id)`.
#[derive(Default)]
pub(crate) struct UnpricedSessions {
    sessions: std::collections::HashMap<(String, String), ScannedSession>,
    /// An assignment a turn's price can't read fails the request.
    fail_closed: bool,
}

impl UnpricedSessions {
    /// Replace each local row of `rows` (no `host_id`, or `"local"`) with
    /// the row its session lists priced: [`session_usage`], each turn at
    /// its own customer's pricing. Blocking IO.
    fn price(
        mut self,
        global_dir: &std::path::Path,
        pricing: &crate::customers::CustomerPricing,
        rows: &mut [serde_json::Value],
    ) -> Result<(), ApiError> {
        // Session turns' dispatch sub-runs live in the global run store.
        let run_store = rupu_orchestrator::runs::RunStore::new(global_dir.join("runs"));
        let mut lookup =
            crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(global_dir));
        let mut prices = crate::customers::PricingMemo::new(pricing);
        for row in rows {
            if row.get("host_id").is_some_and(|h| h != "local") {
                continue;
            }
            let key = (
                row["scope"].as_str().unwrap_or_default().to_string(),
                row["session_id"].as_str().unwrap_or_default().to_string(),
            );
            let Some(ss) = self.sessions.remove(&key) else {
                continue;
            };
            // Each turn priced at its own attribution (R8).
            let usage = session_usage(&ss.dto, &run_store, &mut prices, &mut |tp| {
                turn_price_key(&mut lookup, &ss.dto, tp, self.fail_closed)
            })?;
            let Some(mut priced) = ss.row(Some(&usage)) else {
                continue;
            };
            if let Some(host) = row.get("host_id") {
                priced["host_id"] = host.clone();
            }
            *row = priced;
        }
        Ok(())
    }

    /// [`Self::price`] the page `rows` on the blocking pool.
    pub(crate) async fn price_page(
        self,
        s: &AppState,
        mut rows: Vec<serde_json::Value>,
    ) -> Result<Vec<serde_json::Value>, ApiError> {
        if self.sessions.is_empty() {
            return Ok(rows);
        }
        let global = s.global_dir.clone();
        let pricing = std::sync::Arc::clone(&s.customer_pricing);
        tokio::task::spawn_blocking(move || {
            self.price(&global, &pricing, &mut rows)?;
            Ok(rows)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    }
}

/// Every local session's row, priced: [`collect_unpriced_sessions`] with
/// every row priced.
#[cfg(test)]
pub(crate) fn collect_sessions(
    global_dir: &std::path::Path,
    pricing: &crate::customers::CustomerPricing,
    fail_closed: bool,
) -> Result<Vec<serde_json::Value>, ApiError> {
    let (mut rows, unpriced) = collect_unpriced_sessions(
        global_dir,
        SessionScan {
            workspace: None,
            fail_closed,
        },
    )?;
    unpriced.price(global_dir, pricing, &mut rows)?;
    Ok(rows)
}

/// Session lists default to last activity; archive ordering is explicit.
#[derive(Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionSort {
    UpdatedAt,
    ArchivedAt,
}

pub(crate) fn sort_sessions(rows: &mut [serde_json::Value], sort: Option<SessionSort>) {
    if !matches!(sort, Some(SessionSort::ArchivedAt)) {
        sort_values_newest_first(rows, "updated_at");
        return;
    }
    // Parse RFC3339 so offsets and fractional precision do not change order.
    // Legacy archives have no transition time: use activity without inventing
    // or writing an archived_at field. Stable identity breaks equal-time ties.
    fn at(row: &serde_json::Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
        row["archived_at"]
            .as_str()
            .or_else(|| row["updated_at"].as_str())
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
    }
    rows.sort_by(|a, b| {
        at(b).cmp(&at(a)).then_with(|| {
            (a["host_id"].as_str(), a["session_id"].as_str())
                .cmp(&(b["host_id"].as_str(), b["session_id"].as_str()))
        })
    });
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsQuery {
    /// `updated_at` (default) or `archived_at`, descending before pagination.
    /// Missing archive dates fall back to last activity, without changing records.
    sort: Option<SessionSort>,
    // Flat fields, NOT `#[serde(flatten)] PageQuery` — serde_urlencoded (axum
    // `Query`) cannot deserialize integers through a flattened struct.
    offset: Option<usize>,
    limit: Option<usize>,
    scope: Option<String>,
    /// Absent or `"all"` → fan-out across all hosts (tag each row `host_id`).
    /// `"local"` → local-only.
    /// Any other value → proxy to that remote host.
    #[serde(default)]
    host: Option<String>,
    /// Optional RFC-3339 date-range bounds on `created_at` (perf &
    /// interaction arc, Plan 5 Task 5) — see
    /// `crate::pagination::DateRangeQuery`'s doc comment for the
    /// closed-boundary / lenient-parse contract.
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    /// `?customer=<slug>|none` — see `list_sessions`.
    #[serde(default)]
    customer: Option<String>,
    /// `?q=` — the list query ([`crate::query::sessions::FIELDS`]).
    #[serde(default)]
    q: Option<String>,
    /// `?facets=1` — answer `{rows, facets, facets_partial}`.
    #[serde(default)]
    facets: Option<String>,
}

impl SessionsQuery {
    fn range(&self) -> crate::pagination::DateRangeQuery {
        crate::pagination::DateRangeQuery {
            since: self.since.clone(),
            until: self.until.clone(),
        }
    }
}

/// Optional `?host=<id>` query param for single-session detail/runs/usage
/// endpoints.
#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionHostQuery {
    #[serde(default)]
    pub(crate) host: Option<String>,
}

/// `GET /api/sessions[?host=<id>][&customer=<slug>|none][&q=…]`
///
/// `?customer=` keeps the sessions attributed to that customer (recorded on
/// `session.json` — a slug or `null` — else, for a session that predates
/// customers, the workspace's current assignment — `customer_derived`;
/// `none` = no customer). Unfiltered, a session whose workspace assignment
/// can't be read is listed without customer keys; under a filter that reads
/// a customer that fails the request (500). Each session is priced with its
/// customer's pricing.
///
/// `?q=` ([`crate::query::sessions::FIELDS`]) keeps the sessions it
/// matches, AND-ed with `scope` / `since` / `until` / `customer`, all before
/// anything is paged; `is:active|archived` reads the session's `scope`
/// (and `is:archived` asks the remote hosts for their archived sessions). A
/// remote host's sessions are filtered on the coordinator; a remote whose
/// rows can't report a field the filter reads (no `customer` key: too old
/// to say) is a 501 on `?host=<it>`, and skipped on the fan-out, named in
/// `X-Rupu-Hosts-Without-Customer` (or `X-Rupu-Hosts-Unfilterable`). A bad
/// slug is a 400; a `q` that doesn't parse a 400 `{error, token, code,
/// start, end}`. `?facets=1` answers `{rows, facets, facets_partial}`.
async fn list_sessions(
    State(s): State<AppState>,
    Query(q): Query<SessionsQuery>,
) -> Result<crate::query::ListResponse, crate::query::ListError> {
    let host = q.host.as_deref().unwrap_or("all");
    let filter = crate::query::RowFilter::new(
        crate::customers::CustomerFilter::parse(q.customer.as_deref())?,
        crate::query::ListQuery::parse(q.q.as_deref(), crate::query::sessions::FIELDS)?,
    );
    let facets = crate::query::wants_facets(q.facets.as_deref());
    // The scope a remote host is asked for: the `scope` param, else the
    // archive when the query asks for it alone.
    let remote_scope = q.scope.clone().or_else(|| {
        let query = filter.query.as_ref()?;
        (query.asks_for("is", "archived") && !query.asks_for("is", "active"))
            .then(|| "archived".to_string())
    });
    let scope_param = q.scope.clone();
    let range = q.range();
    let scope = move |v: &serde_json::Value| {
        scope_param
            .as_deref()
            .is_none_or(|sc| v.get("scope").and_then(|x| x.as_str()) == Some(sc))
            && range.contains_str(v.get("created_at").and_then(|x| x.as_str()))
    };

    let (mut rows, unpriced) = if host != "local" && host != "all" {
        // ── Single remote host ─────────────────────────────────────────────
        let conn = crate::api::runs::resolve_host(&s, host)?;
        // Structured session listing — works for SSH hosts (which can't serve
        // the generic `proxy_get_json` GET) by shelling `rupu session list`.
        let mut rows = conn
            .list_sessions(remote_scope.as_deref())
            .await
            .map_err(crate::api::runs::host_list_error)?;
        for row in &mut rows {
            crate::api::host_fanout::tag_session_row(host, remote_scope.as_deref(), row);
        }
        (rows, UnpricedSessions::default())
    } else {
        // ── Local sessions ─────────────────────────────────────────────────
        // Blocking IO (each workspace's assignment is read once). Unpriced:
        // only the sessions on the returned page fold their turns' usage.
        let (local_sessions, unpriced) = {
            let global = s.global_dir.clone();
            let scan = SessionScan {
                workspace: None,
                fail_closed: filter.reads_customer(),
            };
            tokio::task::spawn_blocking(move || collect_unpriced_sessions(&global, scan))
                .await
                .map_err(|e| ApiError::internal(e.to_string()))??
        };
        let local_values: Vec<serde_json::Value> = local_sessions
            .into_iter()
            .map(|mut v| {
                v["host_id"] = serde_json::json!("local");
                v
            })
            .collect();
        let rows = if host == "local" {
            local_values
        } else {
            fan_out_sessions(&s.hosts, remote_scope.as_deref(), local_values).await
        };
        (rows, unpriced)
    };
    // Newest-first by `updated_at` (most recently active first): the order
    // the web's per-host merge relies on. `collect_sessions` walks the
    // session dirs in `read_dir` order, and a connector returns the host's
    // whole list in CLI / mirror order.
    sort_sessions(&mut rows, q.sort);

    let merged = crate::query::filter_merged(rows, &filter, scope, facets);
    if host != "local" && host != "all" {
        if let Some((h, field)) = merged.unfilterable.first() {
            return Err(crate::query::unfilterable_error(h, field).into());
        }
    }
    let page = crate::pagination::PageQuery {
        offset: q.offset,
        limit: q.limit,
    };
    Ok(crate::query::ListResponse {
        headers: merged.headers(),
        facets: facets.then(|| {
            crate::query::facet_counts(&merged.scoped, crate::query::sessions::FIELDS, false)
        }),
        rows: unpriced
            .price_page(&s, crate::pagination::paginate(merged.rows, &page))
            .await?,
    })
}

async fn get_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    // ── Remote proxy ───────────────────────────────────────────────────────────
    if let Some(host) = q.host.as_deref().filter(|h| *h != "local") {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        let mut detail = conn
            .get_session(&id)
            .await
            .map_err(|e| crate::api::runs::host_read_error(host, e))?;
        ensure_usage_block(&mut detail, &s.pricing);
        crate::codename::inject_codename_row(&mut detail, "session_id", Some("agent_name"));
        return Ok(Json(detail));
    }

    // ── Local path (unchanged) ─────────────────────────────────────────────────
    // Try active first, then archive.
    let active_dir = s.global_dir.join("sessions").join(&id);
    let archive_dir = s.global_dir.join("sessions-archive").join(&id);

    let (dir, scope) = if active_dir.is_dir() {
        (active_dir, "active")
    } else if archive_dir.is_dir() {
        (archive_dir, "archived")
    } else {
        return Err(ApiError::not_found(format!("session {id} not found")));
    };

    // load_session_file distinguishes missing (Ok(None)→404) from IO/parse
    // errors on an existing file (Err→500).
    let dto = match load_session_file_with_observation(&dir, true)? {
        Some(dto) => dto,
        None => return Err(ApiError::not_found(format!("session {id} not found"))),
    };

    // Attributed exactly as the list scan does (an unreadable assignment
    // omits the customer keys rather than fail the page), and each turn
    // priced at its own customer's pricing — so the detail matches its list
    // row. Folding the turns' transcripts is blocking IO.
    let (who, usage) = {
        let dto = dto.clone();
        let store = std::sync::Arc::clone(&s.run_store);
        let global = s.global_dir.clone();
        let pricing = std::sync::Arc::clone(&s.customer_pricing);
        crate::api::runs::blocking(move || {
            let mut lookup =
                crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(&global));
            let mut prices = crate::customers::PricingMemo::new(&pricing);
            let who = session_customer(&mut lookup, &dto, false)?;
            let usage = session_usage(&dto, &store, &mut prices, &mut |tp| {
                turn_price_key(&mut lookup, &dto, tp, false)
            })?;
            Ok((who, usage))
        })
        .await?
    };
    let mut val = serde_json::to_value(&dto).map_err(|e| ApiError::internal(e.to_string()))?;
    if let serde_json::Value::Object(ref mut map) = val {
        map.insert(
            "scope".to_string(),
            serde_json::Value::String(scope.to_string()),
        );
        if let Ok(u) = serde_json::to_value(&usage) {
            map.insert("usage".to_string(), u);
        }
        if let Some(who) = &who {
            map.insert("customer".to_string(), serde_json::json!(who.slug));
            map.insert(
                "customer_derived".to_string(),
                serde_json::json!(who.derived),
            );
        }
        let (observation, last) = {
            let dir = dir.clone();
            crate::api::runs::blocking(move || {
                // A GET observes published bytes; it must not create a write
                // lock or clean up stale markers in a recorded/read-only home.
                Ok((
                    compaction::observe(&dir, rupu_launch::proc::process_alive),
                    compaction::last_result(&dir),
                ))
            })
            .await?
        };
        let live = if observation.status == compaction::ObservationStatus::Live {
            observation.marker.as_ref()
        } else {
            None
        };
        map.insert(
            "compacting".to_string(),
            serde_json::json!(observation.compacting()),
        );
        map.insert("compaction".to_string(), serde_json::json!(live));
        map.insert(
            "compaction_observation".to_string(),
            serde_json::json!(observation),
        );
        map.insert("last_compaction".to_string(), serde_json::json!(last));
    }
    crate::codename::inject_codename(&mut val, &dto.session_id, Some(&dto.agent_name));
    Ok(Json(val))
}

/// Minimal projection of `session.json` for the usage-timeline endpoint:
/// just the `runs` array, each carrying its run id + transcript path.
#[derive(Deserialize)]
struct SessionRunsEnvelope {
    #[serde(default)]
    runs: Vec<SessionRunEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct SessionRunEntry {
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    transcript_path: Option<String>,
    /// The turn's own recorded totals (written when it ends) — the fallback
    /// when its transcript is gone.
    #[serde(default)]
    total_tokens_in: u64,
    #[serde(default)]
    total_tokens_out: u64,
    #[serde(default)]
    total_tokens_cached: u64,
    /// When the turn started (RFC 3339): dates its recorded totals for
    /// pricing when its transcript is gone.
    #[serde(default)]
    started_at: Option<String>,
}

/// `GET /api/sessions/:id/usage-timeline[?host=<id>]` — ordered per-turn token
/// series across every run the session recorded (in order, each with its
/// dispatch sub-runs), labeled by run id — live, from the usage fold.
///
/// With `?host=<remote-id>`: proxies to the owning host and forwards the
/// response verbatim. Local/absent: today's on-disk logic unchanged.
async fn get_session_usage_timeline(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    // ── Remote proxy ───────────────────────────────────────────────────────────
    if let Some(host) = q.host.as_deref().filter(|h| *h != "local") {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        let v = conn
            .session_usage_timeline(&id)
            .await
            .map_err(|e| crate::api::runs::host_read_error(host, e))?;
        return Ok(Json(v));
    }

    // ── Local path (unchanged logic, boxed into Value) ─────────────────────────
    let active = s.global_dir.join("sessions").join(&id);
    let archive = s.global_dir.join("sessions-archive").join(&id);
    let dir = if active.is_dir() {
        active
    } else if archive.is_dir() {
        archive
    } else {
        return Err(ApiError::not_found(format!("session {id} not found")));
    };
    let text = std::fs::read_to_string(dir.join("session.json"))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let env: SessionRunsEnvelope =
        serde_json::from_str(&text).unwrap_or(SessionRunsEnvelope { runs: vec![] });
    let (labeled, _) = session_turn_transcripts(&env.runs, &s.run_store);
    let u = crate::usage::transcripts_usage_blocking(labeled).await;
    let v = serde_json::to_value(&u.points).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(v))
}

// ---------------------------------------------------------------------------
// Session runs (per-turn chat view) — /api/sessions/:id/runs
// ---------------------------------------------------------------------------

/// Minimal projection of `session.json` capturing just the `runs` array, used
/// for the per-turn chat view. Mirrors `run_streams::SessionForRunsDto` but
/// additionally retains each turn's `prompt`.
#[derive(Deserialize)]
struct SessionRunsChatEnvelope {
    #[serde(default)]
    runs: Vec<SessionRunChatRecord>,
}

/// One entry in `session.json`'s `runs` array, matching the on-disk field
/// names written by the CLI's `SessionRunRecord`. All fields are
/// `#[serde(default)]` so partial / evolving records still parse. `status` is
/// kept permissive (a `serde_json::Value`) since the CLI serialises it as the
/// snake_case strings `"ok"` / `"error"` / `"aborted"`.
#[derive(Deserialize)]
struct SessionRunChatRecord {
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    transcript_path: String,
    #[serde(default)]
    status: serde_json::Value,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
    #[serde(default)]
    total_tokens_in: u64,
    #[serde(default)]
    total_tokens_out: u64,
    #[serde(default)]
    total_tokens_cached: u64,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    error: Option<String>,
}

/// One turn in a session's chat view: its user prompt, transcript path, and
/// per-turn token/status metadata.
#[derive(Debug, Serialize)]
struct SessionRunRow {
    run_id: String,
    prompt: String,
    transcript_path: String,
    status: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
    tokens_in: u64,
    tokens_out: u64,
    tokens_cached: u64,
    duration_ms: u64,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_observation: Option<runtime_observation::Observation>,
}

impl From<SessionRunChatRecord> for SessionRunRow {
    fn from(r: SessionRunChatRecord) -> Self {
        let status = match r.status {
            serde_json::Value::String(s) => Some(s.to_lowercase()),
            serde_json::Value::Null => None,
            other => Some(other.to_string().to_lowercase()),
        };
        Self {
            run_id: r.run_id,
            prompt: r.prompt,
            transcript_path: r.transcript_path,
            status,
            started_at: r.started_at,
            completed_at: r.completed_at,
            tokens_in: r.total_tokens_in,
            tokens_out: r.total_tokens_out,
            tokens_cached: r.total_tokens_cached,
            duration_ms: r.duration_ms,
            error: r.error,
            runtime_observation: None,
        }
    }
}

/// Pure mapping from `session.json` text → ordered chat rows. Factored out so
/// it's unit-testable without spinning up the axum handler. A parse error is
/// surfaced to the caller (the handler maps it to a 500).
fn session_runs_from_json(text: &str) -> Result<Vec<SessionRunRow>, serde_json::Error> {
    let env: SessionRunsChatEnvelope = serde_json::from_str(text)?;
    Ok(env.runs.into_iter().map(SessionRunRow::from).collect())
}

/// `GET /api/sessions/:id/runs[?host=<id>]` — the session's ordered turns,
/// each with its user prompt, transcript path, status, and per-turn token
/// totals. Backs the web chat view.
///
/// With `?host=<remote-id>`: proxies to the owning host and forwards the
/// response verbatim. Local/absent: resolves active dir first, then archive;
/// 404 when neither exists or `session.json` is missing; 500 on a parse error.
/// A proven exited local worker projects only its exact incomplete run as an
/// error, preserving recorded state in runtime_observation. No file is changed
/// and no completion timestamp is synthesized.
async fn get_session_runs(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    // ── Remote proxy ───────────────────────────────────────────────────────────
    if let Some(host) = q.host.as_deref().filter(|h| *h != "local") {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        let runs = conn
            .session_runs(&id)
            .await
            .map_err(|e| crate::api::runs::host_read_error(host, e))?;
        return Ok(Json(runs));
    }

    // ── Local path (unchanged logic) ───────────────────────────────────────────
    let active = s.global_dir.join("sessions").join(&id);
    let archive = s.global_dir.join("sessions-archive").join(&id);
    let dir = if active.is_dir() {
        active
    } else if archive.is_dir() {
        archive
    } else {
        return Err(ApiError::not_found(format!("session {id} not found")));
    };

    let path = dir.join("session.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ApiError::not_found(format!("session {id} not found")));
        }
        Err(e) => {
            return Err(ApiError::internal(format!(
                "failed to read {}: {e}",
                path.display()
            )));
        }
    };
    let mut rows = session_runs_from_json(&text)
        .map_err(|e| ApiError::internal(format!("failed to parse {}: {e}", path.display())))?;
    if let Some(observation) = runtime_observation::observe(&dir, &text) {
        for row in &mut rows {
            if row.run_id == observation.recorded_active_run_id
                && row.transcript_path == observation.transcript_path
            {
                row.status = Some("error".into());
                row.error = Some(runtime_observation::EXITED.into());
                row.runtime_observation = Some(observation.clone());
            }
        }
    }
    let v = serde_json::to_value(rows).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(v))
}

/// Request body for `POST /api/sessions/:id/send`. A send carries a
/// prompt, skills to invoke (`rupu session send --skill`), or both.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SendBody {
    #[serde(default)]
    project_notes: Option<rupu_runtime::session_notes::ProjectNotesInput>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
}

impl SendBody {
    /// The request for session `id`: a blank prompt is none, and each skill
    /// entry is well-formed and names one skill.
    fn into_request(
        self,
        id: String,
    ) -> Result<crate::session_sender::SendMessageRequest, ApiError> {
        let prompt = self
            .prompt
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        if prompt.is_none() && self.skills.is_empty() {
            return Err(ApiError::bad_request("a send needs a prompt or a skill"));
        }
        let grants = rupu_skills::parse_grants(&self.skills)
            .map_err(|e| ApiError::bad_request(format!("skills: {e}")))?;
        if let Some((entry, _)) = self.skills.iter().zip(&grants).find(|(_, g)| {
            matches!(
                g,
                rupu_skills::SkillGrant::AllGlobal | rupu_skills::SkillGrant::AllProject
            )
        }) {
            let refusal = rupu_skills::RunSkillsError::Wildcard(entry.clone());
            return Err(ApiError::bad_request(format!("skills: {refusal}")));
        }
        if let Some(notes) = &self.project_notes {
            notes.validate().map_err(ApiError::bad_request)?;
        }
        Ok(crate::session_sender::SendMessageRequest {
            project_notes: self.project_notes,
            session_id: id,
            prompt,
            skills: self.skills,
        })
    }
}

/// Optional `?host=<id>` query param for `POST /api/sessions/:id/send`.
/// Absent or `"local"` → local path; a remote id proxies via
/// [`HostConnector::send_session_turn`].
#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SendQuery {
    #[serde(default)]
    host: Option<String>,
}

/// `POST /api/sessions/:id/send[?host=<id>]` — send a message to a live session.
///
/// Without `?host=` (or `?host=local`): uses the configured [`SessionSender`].
/// Returns the new run id plus `host_id: "local"`. 501 when no sender is
/// installed; 400 when the body has neither a prompt nor a skill, or a skill
/// entry is malformed or a wildcard; 404 when the session is missing; 409
/// when the session is stopped.
///
/// With `?host=<remote-id>`: proxies via [`HostConnector::send_session_turn`]
/// and returns `{ "run_id", "host_id" }`. The local session-existence
/// pre-check is skipped for remote sends (the remote CP performs it).
///
/// [`SessionSender`]: crate::session_sender::SessionSender
async fn send_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SendQuery>,
    Json(body): Json<SendBody>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    let req = body.into_request(id.clone())?;

    let host = q.host.as_deref().unwrap_or("local").to_string();

    if host != "local" {
        if req.project_notes.is_some() {
            return Err(ApiError::not_available(
                "Project-note inputs are available only on a local session connection.",
            ));
        }
        let conn = crate::api::runs::resolve_host(&s, &host)?;
        let run_id = conn.send_session_turn(req).await.map_err(|e| {
            crate::api::runs::host_session_request_error(e, |other| {
                crate::api::runs::host_read_error(&host, other)
            })
        })?;
        return Ok(Json(
            serde_json::json!({ "run_id": run_id, "host_id": host }),
        ));
    }

    // Local path: unchanged.
    let sender = s
        .session_sender
        .as_ref()
        .ok_or_else(|| ApiError::not_available("sending requires `rupu cp serve`"))?;

    if req.project_notes.is_some() && !sender.supports_project_notes() {
        return Err(ApiError::not_available(
            "This session sender does not support project-note inputs.",
        ));
    }
    // Best-effort pre-check: 404 for a missing session, 409 for a stopped one.
    let active_dir = s.global_dir.join("sessions").join(&id);
    let archive_dir = s.global_dir.join("sessions-archive").join(&id);
    let dir = if active_dir.is_dir() {
        Some(active_dir)
    } else if archive_dir.is_dir() {
        Some(archive_dir)
    } else {
        None
    };
    if let Some(dir) = dir {
        match load_session_file(&dir)? {
            Some(dto) => {
                if dto.status.as_str() == Some("stopped") {
                    return Err(ApiError::conflict(format!("session {id} is stopped")));
                }
            }
            None => return Err(ApiError::not_found(format!("session {id} not found"))),
        }
        refuse_while_compacting(&s, &id).await?;
    } else {
        return Err(ApiError::not_found(format!("session {id} not found")));
    }

    match sender.send(req).await {
        Ok(run_id) => Ok(Json(
            serde_json::json!({ "run_id": run_id, "host_id": "local" }),
        )),
        Err(crate::session_sender::SendError::Invalid(m)) => Err(ApiError::bad_request(m)),
        Err(crate::session_sender::SendError::Spawn(m)) => Err(ApiError::internal(m)),
    }
}

// ---------------------------------------------------------------------------
// Session archive / restore / delete — /api/sessions/:id/{archive,restore}
// and DELETE /api/sessions/:id
// ---------------------------------------------------------------------------

async fn mutate_session(
    s: &AppState,
    id: &str,
    action: crate::session_mutator::SessionAction,
) -> ApiResult<Json<serde_json::Value>> {
    use crate::session_mutator::SessionMutateError as E;
    let m = s.session_mutator.clone().ok_or_else(|| {
        ApiError::not_available("session archive/delete requires `rupu cp serve`")
    })?;
    m.mutate(id, action).await.map_err(|e| match e {
        E::NotFound(_) => ApiError::not_found(format!("session {id} not found")),
        E::Invalid(msg) => ApiError::conflict(msg),
        E::Failed { message, .. } => ApiError::internal(message),
    })?;
    Ok(Json(serde_json::json!({ "ok": true, "id": id })))
}

/// Map a [`HostConnectorError`] from a proxied session archive/restore/
/// delete call: [`crate::api::runs::host_control_error`], the table every
/// remote control shares (`NotFound` → 404, `Invalid`-shaped → 409, as the
/// local branch's [`mutate_session`] answers; `Unsupported` → 501).
fn map_host_session_mutate_err(e: HostConnectorError) -> ApiError {
    crate::api::runs::host_control_error(e)
}

/// `POST /api/sessions/:id/archive[?host=<id>]`.
///
/// Without `?host=` (or `?host=local`): unchanged — dispatches through the
/// local [`crate::session_mutator::SessionMutator`] port (`mutate_session`).
///
/// With `?host=<remote-id>`: proxies via [`HostConnector::archive_session`]
/// and returns `{ "ok": true, "id", "host_id": "<id>" }`.
async fn archive_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    let host = q.host.as_deref().unwrap_or("local");
    if host != "local" {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        conn.archive_session(&id)
            .await
            .map_err(map_host_session_mutate_err)?;
        return Ok(Json(
            serde_json::json!({ "ok": true, "id": id, "host_id": host }),
        ));
    }
    refuse_while_compacting(&s, &id).await?;
    mutate_session(&s, &id, crate::session_mutator::SessionAction::Archive).await
}

/// `POST /api/sessions/:id/restore[?host=<id>]`. See [`archive_session`]'s doc.
async fn restore_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    let host = q.host.as_deref().unwrap_or("local");
    if host != "local" {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        conn.restore_session(&id)
            .await
            .map_err(map_host_session_mutate_err)?;
        return Ok(Json(
            serde_json::json!({ "ok": true, "id": id, "host_id": host }),
        ));
    }
    mutate_session(&s, &id, crate::session_mutator::SessionAction::Restore).await
}

/// `DELETE /api/sessions/:id[?host=<id>]`. See [`archive_session`]'s doc.
async fn delete_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    let host = q.host.as_deref().unwrap_or("local");
    if host != "local" {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        conn.delete_session(&id)
            .await
            .map_err(map_host_session_mutate_err)?;
        return Ok(Json(
            serde_json::json!({ "ok": true, "id": id, "host_id": host }),
        ));
    }
    refuse_while_compacting(&s, &id).await?;
    mutate_session(&s, &id, crate::session_mutator::SessionAction::Delete).await
}

// ---------------------------------------------------------------------------
// Session stop / compact — /api/sessions/:id/{stop,compact} (local only: no
// host transport carries them)
// ---------------------------------------------------------------------------

/// The local session `id` a stop or compact acts on, read from its active
/// directory: 404 when there is none, 409 when it is archived (the CLI
/// refuses both commands on an archived session).
pub(crate) fn active_session(s: &AppState, id: &str, command: &str) -> ApiResult<SessionDto> {
    let active = s.global_dir.join("sessions").join(id);
    if let Some(dto) = load_session_file(&active)? {
        return Ok(dto);
    }
    let archived = s.global_dir.join("sessions-archive").join(id);
    if load_session_file(&archived)?.is_some() {
        return Err(ApiError::conflict(format!(
            "session {id} is archived; restore it before `{command}`"
        )));
    }
    Err(ApiError::not_found(format!("session {id} not found")))
}

/// 409 while a compaction of the local session `id` runs: the command would
/// write the session under it (`rupu_runtime::services::session_compaction`).
async fn refuse_while_compacting(s: &AppState, id: &str) -> ApiResult<()> {
    let dir = s.global_dir.join("sessions").join(id);
    let live = crate::api::runs::blocking(move || {
        compaction::live(&dir, rupu_launch::proc::process_alive)
            .map_err(|e| ApiError::internal(format!("compaction marker: {e}")))
    })
    .await?;
    match live {
        Some(m) => Err(ApiError::conflict(compaction::busy_message(id, &m))),
        None => Ok(()),
    }
}

/// `POST /api/sessions/:id/stop`: `rupu session stop <id>` — ends the
/// session's worker and its running turn, and marks the session stopped.
/// Answers `{ok, id}` once the session record says stopped.
pub(crate) async fn stop_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    crate::api::fleet::require_local(q.host.as_deref(), "stopping a session")?;
    crate::api::config::require_writable_to(&s, "stopping a session")?;
    active_session(&s, &id, "session stop")?;
    refuse_while_compacting(&s, &id).await?;
    mutate_session(&s, &id, crate::session_mutator::SessionAction::Stop).await
}

/// `POST /api/sessions/:id/hibernate`: `rupu session hibernate <id>` —
/// releases an idle session's worker process now, cancelling nothing: the
/// session stays idle, keeps its queue and message-space membership, and its
/// next send starts a fresh worker. `{ok, id}`; 409 while a turn runs, turns
/// are queued or claimed, for an `ask`-mode session, or an archived one.
pub(crate) async fn hibernate_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(&id)?;
    crate::api::fleet::require_local(q.host.as_deref(), "hibernating a session")?;
    crate::api::config::require_writable_to(&s, "hibernating a session")?;
    active_session(&s, &id, "session hibernate")?;
    refuse_while_compacting(&s, &id).await?;
    mutate_session(&s, &id, crate::session_mutator::SessionAction::Hibernate).await
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct CompactBody {
    /// Context-window size (tokens) to size the compaction against, in place
    /// of the session's stored one; required for a session whose model's
    /// input limit is unknown.
    #[serde(default)]
    window: Option<u32>,
}

/// `POST /api/sessions/:id/compact {window?}`: `rupu session compact`,
/// started detached (it summarizes older turns with a model call). The
/// compaction is recorded first — a marker under the session lock naming
/// this process, then the child it starts — so send, stop, archive, delete
/// and another compact answer 409 while it runs, and the child writes its
/// result only if the session is unchanged. 202 `{ok, id, compaction_id,
/// log}` once it has started; `GET /api/sessions/:id` shows `compacting`
/// and, when it ends, `last_compaction`. 409 while a turn or another
/// compaction is running.
pub(crate) async fn compact_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SessionHostQuery>,
    crate::api::runs::OptionalJson(body): crate::api::runs::OptionalJson<CompactBody>,
) -> ApiResult<(axum::http::StatusCode, Json<serde_json::Value>)> {
    crate::api::runs::validate_id(&id)?;
    crate::api::fleet::require_local(q.host.as_deref(), "compacting a session")?;
    crate::api::config::require_writable_to(&s, "compacting a session")?;
    let window = body.and_then(|b| b.window);
    let dto = active_session(&s, &id, "session compact")?;
    if dto.status.as_str() == Some("running") {
        return Err(ApiError::conflict(format!(
            "session {id} is running a turn; stop it or wait for the turn to end"
        )));
    }
    let m = s
        .session_mutator
        .clone()
        .ok_or_else(|| ApiError::not_available("compacting a session requires `rupu cp serve`"))?;
    let dir = s.global_dir.join("sessions").join(&id);
    let log = dir.join("compact.log");
    let cid = compaction::new_id();
    let record = |pid: u32, start: Option<u64>| {
        let (dir, cid) = (dir.clone(), cid.clone());
        crate::api::runs::blocking(move || {
            compaction::begin(&dir, &cid, pid, start, rupu_launch::proc::process_alive)
                .map_err(|e| ApiError::internal(format!("compaction marker: {e}")))
        })
    };
    if let compaction::Begin::Busy(m) =
        record(std::process::id(), rupu_launch::proc::own_start_stamp()).await?
    {
        return Err(ApiError::conflict(compaction::busy_message(&id, &m)));
    }
    let pid = match m.compact(&id, &cid, window, &log).await {
        Ok(pid) => pid,
        Err(e) => {
            let err = match e {
                crate::session_mutator::SessionMutateError::NotFound(_) => {
                    ApiError::not_found(format!("session {id} not found"))
                }
                crate::session_mutator::SessionMutateError::Invalid(msg) => ApiError::conflict(msg),
                crate::session_mutator::SessionMutateError::Failed { message, .. } => {
                    ApiError::internal(message)
                }
            };
            let (dir, cid, why) = (dir.clone(), cid.clone(), err.1.clone());
            crate::api::runs::blocking(move || {
                compaction::end(&dir, &cid, Some((compaction::Outcome::Failed, why)))
                    .map_err(|e| ApiError::internal(e.to_string()))
            })
            .await?;
            return Err(err);
        }
    };
    // Hand the marker to the child (it takes it over itself too, whichever
    // comes first); once the child is gone the marker is stale.
    record(pid, rupu_launch::proc::start_stamp(pid)).await?;
    Ok((
        axum::http::StatusCode::ACCEPTED,
        Json(serde_json::json!({ "ok": true, "id": id, "compaction_id": cid, "log": log })),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test]
    async fn session_get_observes_compaction_without_writes_or_hiding_readable_history() {
        use tower::ServiceExt;
        let global = tempfile::tempdir().unwrap();
        let id = "ses_compaction_observe";
        let dir = global.path().join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let session = serde_json::json!({"session_id": id, "status": "idle", "agent_name": "reader", "runs": []}).to_string();
        std::fs::write(dir.join("session.json"), &session).unwrap();
        // Deterministically impossible to write-open. Observation must not
        // acquire this lock; locked mutation checks must continue refusing it.
        std::fs::create_dir(dir.join("session.lock")).unwrap();
        let state = AppState::new(global.path().into(), rupu_config::PricingConfig::default());
        let app = routes().with_state(state.clone());
        for (bytes, expected_status, expected_compacting) in [
            (None, "missing", serde_json::json!(false)),
            (
                Some(b"invalid marker".to_vec()),
                "unavailable",
                serde_json::Value::Null,
            ),
            (
                Some(
                    serde_json::to_vec(&compaction::Compaction {
                        id: "cmp_stale".into(),
                        pid: u32::MAX,
                        pid_start: Some(1),
                        started_at: "2026-11-18T00:00:00Z".into(),
                    })
                    .unwrap(),
                ),
                "stale",
                serde_json::json!(false),
            ),
        ] {
            if let Some(bytes) = &bytes {
                std::fs::write(dir.join("compaction.json"), bytes).unwrap();
            }
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("/api/sessions/{id}?host=local"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["session_id"], id);
            assert_eq!(value["compaction_observation"]["status"], expected_status);
            assert_eq!(value["compacting"], expected_compacting);
            assert_eq!(
                std::fs::read_to_string(dir.join("session.json")).unwrap(),
                session
            );
            assert_eq!(std::fs::read(dir.join("compaction.json")).ok(), bytes);
            assert!(dir.join("session.lock").is_dir());
            assert!(refuse_while_compacting(&state, id).await.is_err());
        }
    }

    #[tokio::test]
    async fn archive_sort_precedes_paging_for_instance_and_project_sessions() {
        use tower::ServiceExt;
        let global = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let workspace = rupu_workspace::register(
            &rupu_workspace::WorkspaceStore {
                root: global.path().join("workspaces"),
            },
            project.path(),
        )
        .unwrap();
        for (id, activity, archived) in [
            (
                "recent_archive",
                "2020-01-01T00:00:00Z",
                Some("2026-11-05T12:00:00Z"),
            ),
            (
                "recent_activity",
                "2026-11-04T00:00:00Z",
                Some("2026-11-04T12:00:00Z"),
            ),
            ("legacy", "2026-11-03T00:00:00Z", None),
        ] {
            let dir = global.path().join("sessions-archive").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("session.json"),
                serde_json::json!({
                    "session_id":id, "workspace_id": workspace.id, "status":"idle",
                    "created_at":activity, "updated_at":activity, "archived_at":archived
                })
                .to_string(),
            )
            .unwrap();
        }
        let state = AppState::new(global.path().into(), rupu_config::PricingConfig::default());
        let app = routes()
            .merge(crate::api::projects::routes())
            .with_state(state);
        for base in [
            "/api/sessions?host=local&scope=archived".to_string(),
            format!("/api/projects/{}/sessions?q=is%3Aarchived", workspace.id),
        ] {
            for (suffix, expected) in [
                ("&sort=archived_at&offset=0&limit=1", "recent_archive"),
                ("&sort=archived_at&offset=1&limit=1", "recent_activity"),
                ("&sort=archived_at&offset=2&limit=1", "legacy"),
                ("&offset=0&limit=1", "recent_activity"),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(format!("{base}{suffix}"))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(rows[0]["session_id"], expected);
                if expected == "legacy" {
                    assert!(rows[0].get("archived_at").is_none());
                }
            }
        }
    }

    #[test]
    fn archive_timestamp_projection_preserves_known_and_legacy_records() {
        let old: SessionDto = serde_json::from_value(serde_json::json!({
            "session_id": "legacy", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        assert!(old.archived_at.is_none());
        assert!(serde_json::to_value(old)
            .unwrap()
            .get("archived_at")
            .is_none());
        let new: SessionDto = serde_json::from_value(serde_json::json!({
            "session_id": "new", "updated_at": "2026-01-01T00:00:00Z",
            "archived_at": "2026-11-05T12:00:00Z"
        }))
        .unwrap();
        let projected = serde_json::to_value(new).unwrap();
        assert_eq!(projected["archived_at"], "2026-11-05T12:00:00Z");
        assert_eq!(projected["updated_at"], "2026-01-01T00:00:00Z");
    }

    /// An active session in `workspace` with one turn, updated `day` of
    /// September 2026; the turn's transcript path.
    pub(crate) fn seed_session_with_turn(
        global: &std::path::Path,
        id: &str,
        workspace: &str,
        day: u32,
    ) -> std::path::PathBuf {
        let transcript = global.join("transcripts").join(format!("{id}_t1.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "").unwrap();
        let dir = global.join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let at = format!("2026-09-{day:02}T12:00:00Z");
        let session = serde_json::json!({
            "session_id": id,
            "agent_name": "agent",
            "workspace_id": workspace,
            "created_at": at,
            "updated_at": at,
            "customer": null,
            "runs": [{"run_id": format!("{id}_t1"), "transcript_path": transcript}],
        });
        std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
        transcript
    }

    /// The sessions whose turns a list folded for usage.
    pub(crate) fn folded_sessions(turns: &[(&str, std::path::PathBuf)]) -> Vec<String> {
        turns
            .iter()
            .filter(|(_, t)| crate::usage_index::UsageIndex::global().has_file(t))
            .map(|(id, _)| id.to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_session_list_prices_only_the_page_it_returns() {
        for (host, q) in [
            (Some("local"), None),
            (Some("local"), Some("agent:agent")),
            (None, None),
            (None, Some("agent:agent")),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let turns: Vec<(&str, std::path::PathBuf)> = ["ses_p3", "ses_p2", "ses_p1"]
                .into_iter()
                .zip([3, 2, 1])
                .map(|(id, day)| (id, seed_session_with_turn(tmp.path(), id, "", day)))
                .collect();
            let s = crate::state::AppState::new(
                tmp.path().to_path_buf(),
                rupu_config::PricingConfig::default(),
            );
            let listed = list_sessions(
                State(s),
                Query(SessionsQuery {
                    offset: Some(1),
                    limit: Some(1),
                    host: host.map(String::from),
                    q: q.map(String::from),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
            let ids: Vec<&str> = listed
                .rows
                .iter()
                .map(|r| r["session_id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, ["ses_p2"], "{host:?} {q:?}");
            assert!(listed.rows[0]["usage"].is_object(), "{host:?} {q:?}");
            assert_eq!(folded_sessions(&turns), ["ses_p2"], "{host:?} {q:?}");
        }
    }

    #[tokio::test]
    async fn single_remote_host_session_list_reports_unsupported_as_501() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = crate::api::runs::tests::state_with_fake_host(&tmp, serde_json::json!({}));
        let err = list_sessions(
            State(s),
            Query(SessionsQuery {
                offset: None,
                limit: None,
                scope: None,
                host: Some("host_fake".into()),
                since: None,
                until: None,
                customer: None,
                ..Default::default()
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            axum::response::IntoResponse::into_response(err).status(),
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
    }

    /// SSH bodies arrive unpriced (that connector has no pricing config);
    /// the CP prices them from the reported token counts.
    #[test]
    fn ensure_usage_block_prices_a_body_that_arrived_without_usage() {
        let mut detail = serde_json::json!({
            "session_id": "ses_1",
            "agent_name": "scout",
            "provider_name": "anthropic",
            "model": "opus",
            "total_tokens_in": 10,
            "total_tokens_out": 20,
        });

        ensure_usage_block(&mut detail, &rupu_config::PricingConfig::default());

        let usage = detail.get("usage").expect("unpriced body must be priced");
        assert_eq!(usage["total_tokens"], 30, "priced from in + out");
    }

    #[test]
    fn ensure_usage_block_flags_a_remote_session_with_a_customer() {
        let mut with = serde_json::json!({
            "session_id": "s1", "total_tokens_in": 10, "customer": "acme",
        });
        ensure_usage_block(&mut with, &rupu_config::PricingConfig::default());
        assert_eq!(with["usage"]["pricing_error"], PEER_CUSTOMER_PRICING);
        let mut without = serde_json::json!({
            "session_id": "s1", "total_tokens_in": 10, "customer": null,
        });
        ensure_usage_block(&mut without, &rupu_config::PricingConfig::default());
        assert!(without["usage"].get("pricing_error").is_none(), "{without}");
    }

    /// An HTTP remote already priced its own session with its own config.
    /// Re-pricing it here would silently overwrite that with ours.
    /// A remote session with a customer is priced at the coordinator's
    /// global rates — flagged, since the peer's customer pricing isn't
    /// available here (M5); one without a customer is not flagged.
    #[test]
    fn ensure_usage_block_leaves_an_already_priced_body_alone() {
        let mut detail = serde_json::json!({
            "session_id": "ses_1",
            "total_tokens_in": 10,
            "total_tokens_out": 20,
            "usage": { "total_tokens": 999, "cost_usd": 1.5 },
        });

        ensure_usage_block(&mut detail, &rupu_config::PricingConfig::default());

        assert_eq!(
            detail["usage"]["total_tokens"], 999,
            "the remote's own usage block must survive untouched"
        );
    }

    #[test]
    fn session_rows_codename_stored_else_derived() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        for (id, codename) in [
            ("ses_01J9ZQ3K4M5N6P7Q8R9S0T1V2W", None),
            ("ses_named", Some("cobalt-harbor/heron")),
        ] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let mut j = serde_json::json!({"session_id": id, "agent_name": "triage"});
            if let Some(c) = codename {
                j["codename"] = c.into();
            }
            std::fs::write(dir.join("session.json"), j.to_string()).unwrap();
        }
        let pricing = crate::customers::CustomerPricing::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let rows = collect_sessions(tmp.path(), &pricing, true).unwrap();
        let by = |id: &str| {
            rows.iter()
                .find(|r| r["session_id"] == id)
                .cloned()
                .unwrap()
        };
        let legacy = by("ses_01J9ZQ3K4M5N6P7Q8R9S0T1V2W");
        assert_eq!(
            legacy["codename"],
            rupu_codename::derive_legacy("ses_01J9ZQ3K4M5N6P7Q8R9S0T1V2W", Some("triage"))
        );
        assert_eq!(legacy["codename_derived"], true);
        let named = by("ses_named");
        assert_eq!(named["codename"], "cobalt-harbor/heron");
        assert_eq!(named["codename_derived"], false);
    }

    #[test]
    fn session_usage_from_dto_prices_known_model() {
        let dto = SessionDto {
            session_id: "s1".into(),
            agent_name: "a".into(),
            model: "claude-sonnet-4-6".into(),
            provider_name: "anthropic".into(),
            status: serde_json::Value::String("active".into()),
            total_turns: 3,
            total_tokens_in: 1_000_000,
            total_tokens_out: 0,
            total_tokens_cached: 0,
            created_at: String::new(),
            updated_at: String::new(),
            archived_at: None,
            active_run_id: None,
            last_error: None,
            target: None,
            workspace_id: "w".into(),
            permission_mode: None,
            codename: None,
            runs: Vec::new(),
            runtime_observation: None,
            customer: None,
        };
        let u = session_usage_from_totals(&dto, &rupu_config::PricingConfig::default());
        assert_eq!(u.input_tokens, 1_000_000);
        assert!(u.priced);
        assert!((u.cost_usd.unwrap() - 3.0).abs() < 1e-9);
    }

    /// A session row's `customer` is the one `session.json` recorded — a
    /// slug, or `null` (kept none even when its project is assigned now) —
    /// else, for a session that predates customers, its workspace's current
    /// assignment (derived). A row with none says `null` (never omits the
    /// key), so a coordinator can tell "no customer" from a peer too old to
    /// report one. Unfiltered, a session whose assignment can't be read is
    /// listed WITHOUT the keys; fail-closed (a filter), the scan errors.
    #[test]
    fn session_rows_carry_the_recorded_customer_or_null() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path();
        let store = rupu_workspace::CustomerStore::new(global);
        store
            .create(
                "acme",
                &rupu_workspace::NewCustomer {
                    name: "Acme".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        std::fs::create_dir_all(global.join("workspaces")).unwrap();
        std::fs::write(global.join("workspaces/ws_acme.customer"), "acme\n").unwrap();
        let root = global.join("sessions");
        for (id, extra) in [
            (
                "ses_slug",
                serde_json::json!({"customer": "acme", "workspace_id": "ws_none"}),
            ),
            (
                "ses_null",
                serde_json::json!({"customer": null, "workspace_id": "ws_acme"}),
            ),
            ("ses_legacy", serde_json::json!({"workspace_id": "ws_acme"})),
            (
                "ses_legacy_none",
                serde_json::json!({"workspace_id": "ws_none"}),
            ),
        ] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let mut j = serde_json::json!({"session_id": id, "agent_name": "a"});
            for (k, v) in extra.as_object().unwrap() {
                j[k] = v.clone();
            }
            std::fs::write(dir.join("session.json"), j.to_string()).unwrap();
        }
        let pricing = crate::customers::CustomerPricing::new(
            global.to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let rows = collect_sessions(global, &pricing, true).unwrap();
        let by = |rows: &[serde_json::Value], id: &str| {
            rows.iter()
                .find(|r| r["session_id"] == id)
                .cloned()
                .unwrap()
        };
        let keys = |v: &serde_json::Value| (v["customer"].clone(), v["customer_derived"].clone());
        use serde_json::json;
        assert_eq!(keys(&by(&rows, "ses_slug")), (json!("acme"), json!(false)));
        assert_eq!(keys(&by(&rows, "ses_null")), (json!(null), json!(false)));
        assert_eq!(keys(&by(&rows, "ses_legacy")), (json!("acme"), json!(true)));
        let none = by(&rows, "ses_legacy_none");
        assert!(none.as_object().unwrap().contains_key("customer"));
        assert_eq!(keys(&none), (json!(null), json!(false)));

        // An unreadable assignment: listed without the keys when unfiltered…
        std::fs::remove_file(global.join("workspaces/ws_acme.customer")).unwrap();
        std::fs::create_dir(global.join("workspaces/ws_acme.customer")).unwrap();
        let rows = collect_sessions(global, &pricing, false).unwrap();
        let legacy = by(&rows, "ses_legacy");
        assert!(
            !legacy.as_object().unwrap().contains_key("customer"),
            "{legacy}"
        );
        assert!(!legacy.as_object().unwrap().contains_key("customer_derived"));
        // …a recorded none needs no sidecar…
        assert_eq!(keys(&by(&rows, "ses_null")), (json!(null), json!(false)));
        // …and fail-closed (a filter) is a 500 naming the workspace.
        let err = collect_sessions(global, &pricing, true).unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(err.1.contains("ws_acme"), "{}", err.1);
    }

    /// A `runs` field of an unexpected shape never fails the session parse
    /// (it would turn a readable session into a 500, or drop a remote
    /// body's usage block).
    #[test]
    fn an_odd_runs_shape_reads_as_no_turns() {
        let dto: SessionDto =
            serde_json::from_str(r#"{"session_id":"s1","runs":3}"#).expect("parses");
        assert!(dto.runs.is_empty());
        let dto: SessionDto =
            serde_json::from_str(r#"{"session_id":"s1","runs":[{"run_id":7}]}"#).expect("parses");
        assert!(dto.runs.is_empty());
    }

    /// The detail carries the session's permission mode (the web's Hibernate
    /// is hidden for `ask`), and omits it when the record has none.
    #[test]
    fn permission_mode_is_served_when_recorded() {
        let dto: SessionDto =
            serde_json::from_str(r#"{"session_id":"s1","permission_mode":"ask"}"#).unwrap();
        assert_eq!(
            serde_json::to_value(&dto).unwrap()["permission_mode"],
            "ask"
        );
        let dto: SessionDto = serde_json::from_str(r#"{"session_id":"s1"}"#).unwrap();
        assert!(serde_json::to_value(&dto)
            .unwrap()
            .get("permission_mode")
            .is_none());
    }

    /// A live turn counts from its transcript; a turn whose transcript is
    /// gone still counts its own recorded totals — never silently zero.
    #[test]
    fn session_usage_folds_live_turns_and_keeps_recorded_totals_of_missing_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let live = tmp.path().join("run_live.jsonl");
        let mut body = Vec::new();
        for ev in [
            rupu_transcript::Event::RunStart {
                codename: None,
                run_id: "run_live".into(),
                workspace_id: "w".into(),
                agent: "a".into(),
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                started_at: chrono::Utc::now(),
                mode: rupu_transcript::RunMode::Ask,
                schema: None,
                system_prompt: None,
                customer: None,
                launch_skills: Vec::new(),
                launch_preload_skills: Vec::new(),
                launch_args: Vec::new(),
            },
            rupu_transcript::Event::Usage {
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                served_model: None,
                input_tokens: 70,
                output_tokens: 7,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                purpose: None,
            },
        ] {
            body.extend(serde_json::to_vec(&ev).unwrap());
            body.push(b'\n');
        }
        std::fs::write(&live, body).unwrap();
        let entry = |run_id: &str, tp: &std::path::Path, input: u64| SessionRunEntry {
            run_id: run_id.into(),
            transcript_path: Some(tp.to_string_lossy().into_owned()),
            total_tokens_in: input,
            total_tokens_out: 0,
            total_tokens_cached: 0,
            started_at: None,
        };
        let dto = SessionDto {
            codename: None,
            runtime_observation: None,
            session_id: "s1".into(),
            agent_name: "a".into(),
            model: "claude-sonnet-4-6".into(),
            provider_name: "anthropic".into(),
            status: serde_json::Value::Null,
            total_turns: 2,
            // Stale: only the finished turn is in the session totals.
            total_tokens_in: 900,
            total_tokens_out: 0,
            total_tokens_cached: 0,
            created_at: String::new(),
            updated_at: String::new(),
            archived_at: None,
            active_run_id: Some("run_live".into()),
            last_error: None,
            target: None,
            workspace_id: "w".into(),
            permission_mode: None,
            runs: vec![
                entry("run_gone", &tmp.path().join("archived.jsonl"), 900),
                entry("run_live", &live, 0),
            ],
            customer: None,
        };
        let store = rupu_orchestrator::runs::RunStore::new(tmp.path().join("runs"));
        let u = session_usage(
            &dto,
            &store,
            &mut crate::customers::FlatPricing(&rupu_config::PricingConfig::default()),
            &mut |_| Ok(PriceKey::Customer(None)),
        )
        .unwrap();
        assert_eq!(u.input_tokens, 970);
        assert_eq!(u.output_tokens, 7);
        assert_eq!(u.runs, 1);
        assert!(!u.partial);
    }

    #[test]
    fn session_runs_from_json_maps_turns_in_order() {
        let json = r#"{
            "session_id": "s1",
            "runs": [
                {
                    "run_id": "run_1",
                    "prompt": "first prompt",
                    "transcript_path": "/t/run_1.jsonl",
                    "status": "ok",
                    "started_at": "2026-06-26T00:00:00Z",
                    "completed_at": "2026-06-26T00:01:00Z",
                    "total_tokens_in": 100,
                    "total_tokens_out": 200,
                    "total_tokens_cached": 50,
                    "duration_ms": 1234
                },
                {
                    "run_id": "run_2",
                    "prompt": "second prompt",
                    "transcript_path": "/t/run_2.jsonl",
                    "status": "error",
                    "total_tokens_in": 1,
                    "total_tokens_out": 2,
                    "total_tokens_cached": 3,
                    "duration_ms": 9
                },
                {
                    "run_id": "run_3",
                    "prompt": "third prompt",
                    "transcript_path": "/t/run_3.jsonl",
                    "status": "error",
                    "error": "provider: API error 401",
                    "total_tokens_in": 0,
                    "total_tokens_out": 0,
                    "total_tokens_cached": 0,
                    "duration_ms": 0
                }
            ]
        }"#;
        let rows = session_runs_from_json(json).expect("parse");
        assert_eq!(rows.len(), 3);
        // Order preserved.
        assert_eq!(rows[0].run_id, "run_1");
        assert_eq!(rows[1].run_id, "run_2");
        assert_eq!(rows[2].run_id, "run_3");
        // Prompt + transcript preserved.
        assert_eq!(rows[0].prompt, "first prompt");
        assert_eq!(rows[0].transcript_path, "/t/run_1.jsonl");
        assert_eq!(rows[1].prompt, "second prompt");
        assert_eq!(rows[1].transcript_path, "/t/run_2.jsonl");
        // total_tokens_* mapped to tokens_*.
        assert_eq!(rows[0].tokens_in, 100);
        assert_eq!(rows[0].tokens_out, 200);
        assert_eq!(rows[0].tokens_cached, 50);
        assert_eq!(rows[0].duration_ms, 1234);
        // status lowercased; timestamps surfaced.
        assert_eq!(rows[0].status.as_deref(), Some("ok"));
        assert_eq!(rows[0].started_at.as_deref(), Some("2026-06-26T00:00:00Z"));
        assert_eq!(
            rows[0].completed_at.as_deref(),
            Some("2026-06-26T00:01:00Z")
        );
        assert_eq!(rows[1].status.as_deref(), Some("error"));
        assert_eq!(rows[1].started_at, None);
        // Per-run error is surfaced.
        assert_eq!(rows[0].error, None);
        assert_eq!(rows[2].error.as_deref(), Some("provider: API error 401"));
    }

    #[test]
    fn session_runs_from_json_no_runs_key_is_empty() {
        let rows = session_runs_from_json(r#"{"session_id":"s1"}"#).expect("parse");
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn get_session_runs_reads_active_session() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("sessions").join("sessX");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("session.json"),
            r#"{"session_id":"sessX","runs":[{"run_id":"r1","prompt":"hello","transcript_path":"/t/r1.jsonl"}]}"#,
        )
        .unwrap();
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let resp = get_session_runs(
            State(s),
            Path("sessX".into()),
            Query(SessionHostQuery::default()),
        )
        .await
        .expect("runs should load");
        let arr = resp.0.as_array().expect("array response");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["prompt"], "hello");
    }

    #[tokio::test]
    async fn get_session_runs_missing_session_is_not_found() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let err = get_session_runs(
            State(s),
            Path("nope".into()),
            Query(SessionHostQuery::default()),
        )
        .await
        .expect_err("missing session should 404");
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    use crate::session_mutator::{SessionAction, SessionMutateError, SessionMutator};

    struct StubMutator;
    #[async_trait::async_trait]
    impl SessionMutator for StubMutator {
        async fn mutate(&self, id: &str, action: SessionAction) -> Result<(), SessionMutateError> {
            if id == "missing" {
                return Err(SessionMutateError::NotFound(id.into()));
            }
            if action == SessionAction::Archive && id == "active-running" {
                return Err(SessionMutateError::Invalid("session is running".into()));
            }
            Ok(())
        }
        async fn compact(
            &self,
            _id: &str,
            _compaction_id: &str,
            _window: Option<u32>,
            _log: &std::path::Path,
        ) -> Result<u32, SessionMutateError> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn archive_session_ok_and_not_found_and_409() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().to_path_buf(), Default::default())
            .with_session_mutator(Some(std::sync::Arc::new(StubMutator)));
        let _ = archive_session(
            State(state.clone()),
            Path("s1".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .expect("ok");
        let nf = archive_session(
            State(state.clone()),
            Path("missing".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(nf.0, axum::http::StatusCode::NOT_FOUND);
        let conflict = archive_session(
            State(state.clone()),
            Path("active-running".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.0, axum::http::StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn archive_session_without_adapter_is_501() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().to_path_buf(), Default::default()); // no mutator
        let err = archive_session(
            State(state),
            Path("s1".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::NOT_IMPLEMENTED);
    }

    /// Traversal ids must be rejected with 400 BEFORE the mutator is reached.
    /// The no-mutator state (→ 501) is never hit when the id is invalid, which
    /// proves the guard fires first.
    #[tokio::test]
    async fn archive_session_traversal_id_is_bad_request() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().to_path_buf(), Default::default());
        let err = archive_session(
            State(state),
            Path("../../etc".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn restore_session_traversal_id_is_bad_request() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().to_path_buf(), Default::default());
        let err = restore_session(
            State(state),
            Path("../../etc".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn delete_session_traversal_id_is_bad_request() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().to_path_buf(), Default::default());
        let err = delete_session(
            State(state),
            Path("../../etc".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn archive_session_absent_host_matches_explicit_host_local() {
        // Back-compat proof, mirroring the runs.rs equivalent: an absent
        // `?host=` and an explicit `?host=local` must both dispatch through
        // the local `SessionMutator` port and produce the same response
        // shape (no `host_id` key — unlike the remote branch).
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().to_path_buf(), Default::default())
            .with_session_mutator(Some(std::sync::Arc::new(StubMutator)));

        let absent = archive_session(
            State(state.clone()),
            Path("s1".to_string()),
            Query(SessionHostQuery::default()),
        )
        .await
        .expect("absent host should archive locally")
        .0;
        let explicit_local = archive_session(
            State(state.clone()),
            Path("s1".to_string()),
            Query(SessionHostQuery {
                host: Some("local".into()),
            }),
        )
        .await
        .expect("host=local should archive locally")
        .0;

        assert_eq!(absent, serde_json::json!({ "ok": true, "id": "s1" }));
        assert_eq!(
            explicit_local,
            serde_json::json!({ "ok": true, "id": "s1" })
        );
    }

    #[tokio::test]
    async fn archive_session_unknown_host_is_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(tmp.path().to_path_buf(), Default::default());
        let err = archive_session(
            State(state),
            Path("s1".to_string()),
            Query(SessionHostQuery {
                host: Some("host_nonexistent".into()),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    use crate::session_sender::{SendError, SendMessageRequest, SessionSender};
    use std::sync::{Arc, Mutex};

    /// Captures the last `SendMessageRequest` and returns a canned run id.
    struct MockSender {
        last: Mutex<Option<SendMessageRequest>>,
        run_id: String,
    }

    #[async_trait::async_trait]
    impl SessionSender for MockSender {
        async fn send(&self, req: SendMessageRequest) -> Result<String, SendError> {
            *self.last.lock().unwrap() = Some(req);
            Ok(self.run_id.clone())
        }
    }

    /// Write a minimal active `session.json` for `id` under `global_dir`.
    fn write_active_session(global_dir: &std::path::Path, id: &str, status: &str) {
        let dir = global_dir.join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("session.json"),
            format!(r#"{{"session_id":"{id}","status":"{status}"}}"#),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn send_session_invokes_sender_and_returns_run_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_active_session(tmp.path(), "sess1", "active");
        let mock = Arc::new(MockSender {
            last: Mutex::new(None),
            run_id: "run_abc".into(),
        });
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        )
        .with_session_sender(Some(mock.clone()));

        let resp = send_session(
            State(s),
            Path("sess1".into()),
            Query(SendQuery { host: None }),
            Json(SendBody {
                project_notes: None,
                prompt: Some("hi".into()),
                skills: Vec::new(),
            }),
        )
        .await
        .expect("send should succeed");
        assert_eq!(resp.0["run_id"], "run_abc");

        let captured = mock.last.lock().unwrap().clone().expect("request captured");
        assert_eq!(captured.session_id, "sess1");
        assert_eq!(captured.prompt.as_deref(), Some("hi"));
    }

    #[tokio::test]
    async fn send_session_without_sender_is_not_implemented() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        ); // session_sender: None

        let err = send_session(
            State(s),
            Path("sess1".into()),
            Query(SendQuery { host: None }),
            Json(SendBody {
                project_notes: None,
                prompt: Some("hi".into()),
                skills: Vec::new(),
            }),
        )
        .await
        .expect_err("no sender should error");
        assert_eq!(err.0, axum::http::StatusCode::NOT_IMPLEMENTED);
    }

    #[tokio::test]
    async fn send_session_empty_prompt_is_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockSender {
            last: Mutex::new(None),
            run_id: "run_abc".into(),
        });
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        )
        .with_session_sender(Some(mock));

        let err = send_session(
            State(s),
            Path("sess1".into()),
            Query(SendQuery { host: None }),
            Json(SendBody {
                project_notes: None,
                prompt: Some("   ".into()),
                skills: Vec::new(),
            }),
        )
        .await
        .expect_err("empty prompt should error");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
    }

    /// POST `body` (the web's JSON) to an active local session `sess1`
    /// through a capturing sender.
    async fn send_json(
        body: serde_json::Value,
    ) -> (
        ApiResult<Json<serde_json::Value>>,
        Option<SendMessageRequest>,
    ) {
        let tmp = tempfile::TempDir::new().unwrap();
        write_active_session(tmp.path(), "sess1", "active");
        let mock = Arc::new(MockSender {
            last: Mutex::new(None),
            run_id: "run_abc".into(),
        });
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        )
        .with_session_sender(Some(mock.clone()));
        let out = send_session(
            State(s),
            Path("sess1".into()),
            Query(SendQuery { host: None }),
            Json(serde_json::from_value(body).unwrap()),
        )
        .await;
        let captured = mock.last.lock().unwrap().clone();
        (out, captured)
    }

    #[tokio::test]
    async fn project_notes_refuse_unsupported_sender_without_submission() {
        let (result, sent) = send_json(serde_json::json!({"prompt":"Review", "project_notes": {
            "project_id":"ws_one", "notes":[{"note_id":"note_one","expected_revision":1}]
        }}))
        .await;
        assert_eq!(
            result.unwrap_err().0,
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
        assert!(sent.is_none());
        let (result, sent) = send_json(serde_json::json!({"prompt":"Review", "project_notes": {
            "project_id":"ws_one", "notes":[{"note_id":"note_one","expected_revision":0}]
        }}))
        .await;
        assert_eq!(result.unwrap_err().0, axum::http::StatusCode::BAD_REQUEST);
        assert!(sent.is_none());
    }

    #[tokio::test]
    async fn project_notes_refuse_remote_before_resolving_a_host() {
        let tmp = tempfile::tempdir().unwrap();
        let state = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let body = serde_json::from_value(serde_json::json!({"prompt":"Review", "project_notes": {
            "project_id":"ws_one", "notes":[{"note_id":"note_one","expected_revision":1}]
        }}))
        .unwrap();
        let result = send_session(
            State(state),
            Path("ses_one".into()),
            Query(SendQuery {
                host: Some("remote_missing".into()),
            }),
            Json(body),
        )
        .await;
        assert_eq!(
            result.unwrap_err().0,
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
    }

    #[tokio::test]
    async fn send_session_forwards_operator_skills() {
        let (out, captured) = send_json(serde_json::json!({
            "prompt": "summarise x.pdf",
            "skills": ["pdf", "project:notes"]
        }))
        .await;
        assert_eq!(out.expect("ok").0["run_id"], "run_abc");
        let captured = captured.expect("sent");
        assert_eq!(captured.prompt.as_deref(), Some("summarise x.pdf"));
        assert_eq!(captured.skills, ["pdf", "project:notes"]);
    }

    #[tokio::test]
    async fn send_with_only_a_skill_and_no_prompt_is_accepted() {
        let (out, captured) = send_json(serde_json::json!({
            "prompt": "",
            "skills": ["pdf"]
        }))
        .await;
        assert_eq!(out.expect("ok").0["run_id"], "run_abc");
        let captured = captured.expect("sent");
        assert_eq!(captured.prompt, None);
        assert_eq!(captured.skills, ["pdf"]);

        let (out, captured) = send_json(serde_json::json!({ "skills": ["pdf"] })).await;
        assert_eq!(out.expect("ok").0["run_id"], "run_abc");
        assert_eq!(captured.expect("sent").prompt, None);
    }

    #[tokio::test]
    async fn send_with_neither_prompt_nor_skill_is_400() {
        for body in [
            serde_json::json!({ "prompt": "  " }),
            serde_json::json!({ "prompt": "", "skills": [] }),
            serde_json::json!({}),
        ] {
            let (out, captured) = send_json(body.clone()).await;
            let err = out.expect_err("nothing to send");
            assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(err.1, "a send needs a prompt or a skill", "{body}");
            assert!(captured.is_none(), "nothing sent for {body}");
        }
    }

    #[tokio::test]
    async fn send_with_a_wildcard_skill_is_400() {
        for (entry, want) in [
            (
                "*",
                "skills: skill entry \"*\" is a wildcard; invoke one skill by name",
            ),
            (
                "project:*",
                "skills: skill entry \"project:*\" is a wildcard; invoke one skill by name",
            ),
        ] {
            let (out, captured) = send_json(serde_json::json!({
                "prompt": "hi",
                "skills": ["pdf", entry]
            }))
            .await;
            let err = out.expect_err("a wildcard is refused");
            assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(err.1, want);
            assert!(captured.is_none(), "nothing sent");
        }
        let (out, captured) = send_json(serde_json::json!({ "skills": ["--mode"] })).await;
        let err = out.expect_err("a malformed entry is refused");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.1.starts_with("skills: "), "{}", err.1);
        assert!(captured.is_none(), "nothing sent");
    }

    /// The local sender's refusal (the CLI resolving the operator's skills
    /// and exiting 1) reaches the client as a 400 with the CLI's message.
    #[tokio::test]
    async fn a_refused_local_send_is_400_with_the_senders_message() {
        struct Refusing;
        #[async_trait::async_trait]
        impl SessionSender for Refusing {
            async fn send(&self, _req: SendMessageRequest) -> Result<String, SendError> {
                Err(SendError::Invalid(
                    "[error] skills: unknown skill \"pdff\" (did you mean pdf?)".into(),
                ))
            }
        }
        let tmp = tempfile::TempDir::new().unwrap();
        write_active_session(tmp.path(), "sess1", "active");
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        )
        .with_session_sender(Some(Arc::new(Refusing)));
        let err = send_session(
            State(s),
            Path("sess1".into()),
            Query(SendQuery { host: None }),
            Json(SendBody {
                project_notes: None,
                prompt: None,
                skills: vec!["pdff".into()],
            }),
        )
        .await
        .expect_err("refused");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(
            err.1,
            "[error] skills: unknown skill \"pdff\" (did you mean pdf?)"
        );
    }

    // Minor finding: a remote CP-of-CP hop's own 409 refusal must surface as
    // 409 here too, not fall through to the generic 500 `other` arm.
    #[test]
    fn map_host_session_mutate_err_preserves_remote_409_as_conflict() {
        let err =
            map_host_session_mutate_err(HostConnectorError::Remote(409, "still running".into()));
        assert_eq!(err.0, axum::http::StatusCode::CONFLICT);
    }

    // ── Date-range filtering (perf & interaction arc, Plan 5 Task 5) ─────────

    fn write_session_with_created_at(root: &std::path::Path, session_id: &str, created_at: &str) {
        let dir = root.join("sessions").join(session_id);
        std::fs::create_dir_all(&dir).unwrap();
        let session = serde_json::json!({
            "session_id": session_id,
            "agent_name": "agent",
            "created_at": created_at,
            "updated_at": created_at,
        });
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_string(&session).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn list_sessions_since_until_narrows_before_pagination() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_session_with_created_at(tmp.path(), "sess_early", "2026-08-01T12:00:00Z");
        write_session_with_created_at(tmp.path(), "sess_mid", "2026-08-10T12:00:00Z");
        write_session_with_created_at(tmp.path(), "sess_late", "2026-08-20T12:00:00Z");

        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );

        let rows = list_sessions(
            State(s),
            Query(SessionsQuery {
                offset: None,
                limit: None,
                scope: None,
                host: Some("local".into()),
                since: Some("2026-08-05T00:00:00Z".into()),
                until: Some("2026-08-15T00:00:00Z".into()),
                customer: None,
                ..Default::default()
            }),
        )
        .await
        .expect("ok")
        .rows;

        assert_eq!(rows.len(), 1, "only sess_mid falls in [Aug 5, Aug 15]");
        assert_eq!(rows[0]["session_id"], serde_json::json!("sess_mid"));
    }

    // ── Per-host time order (the web's per-host merge relies on it) ──────────

    fn write_session_updated_at(root: &std::path::Path, session_id: &str, updated_at: &str) {
        let dir = root.join("sessions").join(session_id);
        std::fs::create_dir_all(&dir).unwrap();
        let session = serde_json::json!({
            "session_id": session_id,
            "agent_name": "agent",
            "created_at": "2026-08-01T00:00:00Z",
            "updated_at": updated_at,
        });
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_string(&session).unwrap(),
        )
        .unwrap();
    }

    fn session_ids(rows: &[serde_json::Value]) -> Vec<&str> {
        rows.iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn local_session_list_pages_newest_first_by_updated_at() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Names and times deliberately disagree, so `read_dir` order (by name
        // or by anything else) is not the time order.
        for (id, at) in [
            ("sess_a", "2026-08-03T00:00:00Z"),
            ("sess_b", "2026-08-01T00:00:00Z"),
            ("sess_c", "2026-08-05T00:00:00Z"),
            ("sess_d", "2026-08-02T00:00:00Z"),
            ("sess_e", "2026-08-04T00:00:00Z"),
        ] {
            write_session_updated_at(tmp.path(), id, at);
        }
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let page = |offset, limit| {
            list_sessions(
                State(s.clone()),
                Query(SessionsQuery {
                    offset: Some(offset),
                    limit: Some(limit),
                    scope: None,
                    host: Some("local".into()),
                    since: None,
                    until: None,
                    customer: None,
                    ..Default::default()
                }),
            )
        };
        let all = page(0, 20).await.expect("ok").rows;
        assert_eq!(
            session_ids(&all),
            ["sess_c", "sess_e", "sess_a", "sess_d", "sess_b"]
        );
        // Sorted BEFORE paging: page 0 is the newest two, page 1 the next.
        let p0 = page(0, 2).await.expect("ok").rows;
        assert_eq!(session_ids(&p0), ["sess_c", "sess_e"]);
        let p1 = page(2, 2).await.expect("ok").rows;
        assert_eq!(session_ids(&p1), ["sess_a", "sess_d"]);
    }

    #[tokio::test]
    async fn single_remote_session_list_pages_newest_first_by_updated_at() {
        let tmp = tempfile::TempDir::new().unwrap();
        // The connector hands back the host's whole list unsorted.
        let s = crate::api::runs::tests::state_with_fake_host(
            &tmp,
            serde_json::json!({ "sessions": [
                {"session_id": "sess_a", "agent_name": "x", "updated_at": "2026-08-03T00:00:00Z"},
                {"session_id": "sess_b", "agent_name": "x", "updated_at": "2026-08-01T00:00:00Z"},
                {"session_id": "sess_c", "agent_name": "x", "updated_at": "2026-08-05T00:00:00Z"},
                {"session_id": "sess_d", "agent_name": "x", "updated_at": "2026-08-02T00:00:00Z"},
            ]}),
        );
        let page = |offset, limit| {
            list_sessions(
                State(s.clone()),
                Query(SessionsQuery {
                    offset: Some(offset),
                    limit: Some(limit),
                    scope: None,
                    host: Some("host_fake".into()),
                    since: None,
                    until: None,
                    customer: None,
                    ..Default::default()
                }),
            )
        };
        let p0 = page(0, 2).await.expect("ok").rows;
        assert_eq!(session_ids(&p0), ["sess_c", "sess_a"]);
        let p1 = page(2, 2).await.expect("ok").rows;
        assert_eq!(session_ids(&p1), ["sess_d", "sess_b"]);
        assert!(p0.iter().all(|r| r["host_id"] == "host_fake"));
    }

    #[tokio::test]
    async fn list_sessions_bad_until_degrades_to_unfiltered_not_500() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_session_with_created_at(tmp.path(), "sess_a", "2026-08-01T12:00:00Z");

        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );

        let rows = list_sessions(
            State(s),
            Query(SessionsQuery {
                offset: None,
                limit: None,
                scope: None,
                host: Some("local".into()),
                since: None,
                until: Some("not-a-timestamp".into()),
                customer: None,
                ..Default::default()
            }),
        )
        .await
        .expect("a malformed until must degrade, never error")
        .rows;
        assert_eq!(rows.len(), 1);
    }
}

/// Settings are local to the session and take effect when the next turn starts.
/// Existing turns keep their provider and grant; the agent definition is unchanged.
async fn get_settings(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SendQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    tokio::task::spawn_blocking(move || settings_response(&s, &id, q.host.as_deref(), None))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
}
async fn put_settings(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SendQuery>,
    Json(settings): Json<rupu_runtime::session_settings::SessionSettings>,
) -> ApiResult<Json<serde_json::Value>> {
    tokio::task::spawn_blocking(move || {
        settings_response(&s, &id, q.host.as_deref(), Some(settings))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
}
/// The same strict layer selection as session run_turn_inner: customer follows
/// the recorded launch directory, with project-root fallback, never CP cwd.
pub(super) fn session_config(
    s: &AppState,
    project_root: Option<&std::path::Path>,
    launch_dir: Option<&std::path::Path>,
    workspace_path: &std::path::Path,
) -> ApiResult<rupu_config::Config> {
    if !workspace_path.is_absolute()
        || project_root.is_some_and(|path| !path.is_absolute())
        || launch_dir.is_some_and(|path| !path.is_absolute())
    {
        return Err(ApiError::conflict(
            "session configuration scope is missing or invalid",
        ));
    }
    let paths = rupu_workspace::config_paths(
        &s.global_dir,
        project_root,
        launch_dir.unwrap_or(workspace_path),
    )
    .map_err(|e| ApiError::conflict(format!("session configuration unavailable: {e}")))?;
    rupu_config::layer_files_locked(paths.layers())
        .map_err(|e| ApiError::conflict(format!("session configuration unavailable: {e}")))
}

#[derive(Deserialize)]
struct SettingsScope {
    session_id: String,
    workspace_path: std::path::PathBuf,
    project_root: Option<std::path::PathBuf>,
    launch_dir: Option<std::path::PathBuf>,
}

fn settings_response(
    s: &AppState,
    id: &str,
    host: Option<&str>,
    update: Option<rupu_runtime::session_settings::SessionSettings>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(id)?;
    if host.is_some_and(|h| h != "local") {
        return Err(ApiError::not_available(
            "session settings require a direct connection to the owning host",
        ));
    }
    if update.is_some() {
        crate::api::config::require_writable_to(s, "changing session settings")?;
    }
    let dto = active_session(s, id, "settings")?;
    let dir = s.global_dir.join("sessions").join(id);
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.join("session.json")).map_err(|e| ApiError::internal(e.to_string()))?,
    )
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let settings = if let Some(mut settings) = update {
        let scope: SettingsScope = serde_json::from_value(record.clone())
            .map_err(|_| ApiError::conflict("session configuration scope is missing or invalid"))?;
        if scope.session_id != id {
            return Err(ApiError::conflict("session record identity mismatch"));
        }
        let config = session_config(
            s,
            scope.project_root.as_deref(),
            scope.launch_dir.as_deref(),
            &scope.workspace_path,
        )?;
        // This existing endpoint edits builtin settings only. Older editors
        // cannot clear or replace a frozen MCP override by omitting its field.
        settings.mcp = rupu_runtime::session_settings::SessionSettings::read(&dir)
            .map_err(|e| ApiError::internal(e.to_string()))?
            .mcp;
        settings
            .validate_with_config(&config)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        settings
            .save_with_config(&dir, &config)
            .map_err(|e| ApiError::conflict(e.to_string()))?
    } else {
        rupu_runtime::session_settings::SessionSettings::read(&dir)
            .map_err(|e| ApiError::internal(e.to_string()))?
    };
    Ok(Json(serde_json::json!({
        "session_id": id, "host_id": "local", "settings": settings,
        "defaults": { "provider": dto.provider_name, "model": dto.model, "effort": record["effort"], "tools": record["agent_tools"] },
        "applies": "next_turn", "permission_mode": record["permission_mode"],
        "tools": crate::api::tools::catalog(),
        "history": "The conversation is retained. The selected provider receives Rupu's normalized message history on the next turn. Provider-specific options and learned model limits are re-resolved when the model changes."
    })))
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    struct SettingsLauncher;
    #[async_trait::async_trait]
    impl crate::launcher::RunLauncher for SettingsLauncher {
        async fn launch(
            &self,
            _req: crate::launcher::LaunchRequest,
        ) -> Result<String, crate::launcher::LaunchError> {
            unreachable!("settings updates do not launch runs")
        }
    }
    #[test]
    fn settings_preserve_history_reject_wrong_host_and_detect_stale_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions/ses_settings");
        std::fs::create_dir_all(&dir).unwrap();
        let record = serde_json::json!({"session_id":"ses_settings","workspace_path":tmp.path(),"provider_name":"anthropic","model":"original","status":"idle","agent_tools":["read_file"],"message_history":[{"private":"retained"}]});
        let bytes = serde_json::to_vec(&record).unwrap();
        std::fs::write(dir.join("session.json"), &bytes).unwrap();
        let state = AppState::new(tmp.path().to_owned(), Default::default());
        let first = settings_response(&state, "ses_settings", Some("local"), None)
            .unwrap()
            .0;
        assert_eq!(first["settings"]["revision"], 0);
        assert!(first.get("message_history").is_none());
        let edit = rupu_runtime::session_settings::SessionSettings {
            model: Some("next".into()),
            tools: Some(vec![]),
            ..Default::default()
        };
        assert!(
            settings_response(&state, "ses_settings", Some("local"), Some(edit.clone())).is_err()
        );
        assert!(!dir.join("settings.json").exists());
        let state = state.with_launcher(Some(std::sync::Arc::new(SettingsLauncher)));
        let saved = settings_response(&state, "ses_settings", Some("local"), Some(edit.clone()))
            .unwrap()
            .0;
        assert_eq!(saved["settings"]["model"], "next");
        assert_eq!(saved["defaults"]["model"], "original");
        assert_eq!(
            settings_response(&state, "ses_settings", Some("local"), Some(edit))
                .unwrap_err()
                .0,
            axum::http::StatusCode::CONFLICT
        );
        assert_eq!(
            settings_response(&state, "ses_settings", Some("remote"), None)
                .unwrap_err()
                .0,
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
        assert_eq!(
            settings_response(&state, "../ses_settings", None, None)
                .unwrap_err()
                .0,
            axum::http::StatusCode::BAD_REQUEST
        );
        let invalid = rupu_runtime::session_settings::SessionSettings {
            revision: 1,
            tools: Some(vec!["unknown_tool".into()]),
            ..Default::default()
        };
        assert_eq!(
            settings_response(&state, "ses_settings", None, Some(invalid))
                .unwrap_err()
                .0,
            axum::http::StatusCode::BAD_REQUEST
        );
        assert_eq!(std::fs::read(dir.join("session.json")).unwrap(), bytes);
        let archived = tmp.path().join("sessions-archive");
        std::fs::create_dir_all(&archived).unwrap();
        std::fs::rename(&dir, archived.join("ses_settings")).unwrap();
        assert_eq!(
            settings_response(&state, "ses_settings", None, None)
                .unwrap_err()
                .0,
            axum::http::StatusCode::CONFLICT
        );
    }
    #[test]
    fn account_effort_settings_use_exact_project_layer_and_reject_invalid_scope_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".rupu")).unwrap();
        std::fs::write(
            tmp.path().join("config.toml"),
            "[providers.review]\nkind='anthropic'\n",
        )
        .unwrap();
        let project_config = project.join(".rupu/config.toml");
        std::fs::write(&project_config, "[providers.review]\nkind='openai_codex'\n").unwrap();
        let dir = tmp.path().join("sessions/ses_account");
        std::fs::create_dir_all(&dir).unwrap();
        let record = serde_json::json!({"session_id":"ses_account","provider_name":"review","model":"gpt-6.1-sol","status":"idle","workspace_path":project,"project_root":project,"launch_dir":project,"message_history":[{"text":"retained"}]});
        let original = serde_json::to_vec(&record).unwrap();
        std::fs::write(dir.join("session.json"), &original).unwrap();
        let state = AppState::new(tmp.path().into(), Default::default())
            .with_launcher(Some(std::sync::Arc::new(SettingsLauncher)));
        let edit = rupu_runtime::session_settings::SessionSettings {
            provider: Some("review".into()),
            model: Some("gpt-6.1-sol".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        let saved = settings_response(&state, "ses_account", None, Some(edit.clone()))
            .unwrap()
            .0;
        assert_eq!(saved["settings"]["provider"], "review");
        assert_eq!(saved["settings"]["effort"], "high");
        assert_eq!(std::fs::read(dir.join("session.json")).unwrap(), original);
        let stored = std::fs::read(dir.join("settings.json")).unwrap();
        let next = rupu_runtime::session_settings::SessionSettings {
            revision: 1,
            ..edit
        };
        std::fs::write(&project_config, "invalid=[").unwrap();
        assert_eq!(
            settings_response(&state, "ses_account", None, Some(next.clone()))
                .unwrap_err()
                .0,
            axum::http::StatusCode::CONFLICT
        );
        assert_eq!(std::fs::read(dir.join("settings.json")).unwrap(), stored);
        // An invalid explicit account vendor never inherits a provider-looking name.
        std::fs::write(&project_config, "[providers.review]\nkind='openai-compatible'\ndefault_model='gpt-6.1-sol'\nbase_url='http://localhost'\n").unwrap();
        assert_eq!(
            settings_response(&state, "ses_account", None, Some(next.clone()))
                .unwrap_err()
                .0,
            axum::http::StatusCode::BAD_REQUEST
        );
        let mut missing = record.clone();
        missing.as_object_mut().unwrap().remove("workspace_path");
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_vec(&missing).unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings_response(&state, "ses_account", None, Some(next))
                .unwrap_err()
                .0,
            axum::http::StatusCode::CONFLICT
        );
        assert_eq!(std::fs::read(dir.join("settings.json")).unwrap(), stored);
    }

    #[test]
    fn account_effort_configuration_uses_launch_directory_customer_before_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("global");
        let project = tmp.path().join("project");
        let launch = tmp.path().join("launch");
        for path in [&global, &project, &launch] {
            std::fs::create_dir_all(path).unwrap();
        }
        let store = rupu_workspace::CustomerStore::new(&global);
        for (slug, path, kind) in [
            ("project-owner", &project, "anthropic"),
            ("launch-owner", &launch, "openai_codex"),
        ] {
            store
                .create(
                    slug,
                    &rupu_workspace::NewCustomer {
                        name: slug.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .assign(slug, rupu_workspace::ProjectRef::Path(path))
                .unwrap();
            std::fs::write(
                store.config_path(slug),
                format!("[providers.review]\nkind='{kind}'\n"),
            )
            .unwrap();
        }
        let state = AppState::new(global, Default::default());
        let config = session_config(&state, Some(&project), Some(&launch), &project).unwrap();
        assert!(
            rupu_runtime::session_settings::reasoning_levels_with_config(
                &config,
                "review",
                "gpt-6.1-sol"
            )
            .contains(&"high")
        );
        std::fs::write(store.config_path("launch-owner"), "invalid=[").unwrap();
        assert!(
            session_config(&state, Some(&project), Some(&launch), &project).is_err(),
            "must not fall back to project/global config"
        );
    }
}

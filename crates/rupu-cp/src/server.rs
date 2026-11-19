use crate::state::AppState;
use axum::{
    extract::Request,
    http::{HeaderName, StatusCode},
    middleware::{from_fn, from_fn_with_state, Next},
    response::Response,
    routing::get,
    Router,
};
use std::sync::Arc;
use tower_http::{
    classify::ServerErrorsFailureClass,
    trace::{OnFailure, TraceLayer},
};
use tracing::Level;

/// Liveness probe. The body stays the bare `ok` every existing consumer
/// compares against; the serving PID and crate version ride along as
/// response headers so a second `rupu cp serve` that loses the bind race
/// can report which process already owns the port (`rupu_cp::bind`).
async fn healthz() -> ([(HeaderName, String); 2], &'static str) {
    (
        [
            (
                HeaderName::from_static(crate::HEALTHZ_PID_HEADER),
                std::process::id().to_string(),
            ),
            (
                HeaderName::from_static(crate::HEALTHZ_VERSION_HEADER),
                env!("CARGO_PKG_VERSION").to_string(),
            ),
        ],
        "ok",
    )
}

/// Every `/api/*` route, no auth layer: the in-process MCP caller's router.
pub(crate) fn api_routes() -> Router<AppState> {
    let router = Router::new()
        .merge(crate::api::mcp_credentials::routes())
        .merge(crate::api::agentiflows::routes())
        .merge(crate::api::agentiflow_defs::routes())
        .merge(crate::api::messages::routes())
        .merge(crate::api::children::routes())
        .merge(crate::api::board::routes())
        .merge(crate::api::coordination_history::routes())
        .merge(crate::api::operator_board::routes())
        .merge(crate::api::board_work::routes())
        .merge(crate::api::assets::routes())
        .merge(crate::api::autoflows::routes())
        .merge(crate::api::autoflow_claims::routes())
        .merge(crate::api::projects::routes())
        .merge(crate::api::project_notes::routes())
        .merge(crate::api::customers::routes())
        .merge(crate::api::launch_preview::routes())
        .merge(crate::api::config::routes())
        .merge(crate::api::runs::routes())
        .merge(crate::api::agents::routes())
        .merge(crate::api::workflows::routes())
        .merge(crate::api::sessions::routes())
        .merge(crate::api::source::routes())
        .merge(crate::api::code::routes())
        .merge(crate::api::transcript::routes())
        .merge(crate::api::transcripts::routes())
        .merge(crate::api::usage::routes())
        .merge(crate::api::usage_outliers::routes())
        .merge(crate::api::workers::routes())
        .merge(crate::api::coverage::routes())
        .merge(crate::api::findings::routes())
        .merge(crate::api::findings_import_review::routes())
        .merge(crate::api::query::routes())
        .merge(crate::api::dashboard::routes())
        .merge(crate::api::events::routes())
        .merge(crate::api::graph::routes())
        .merge(crate::api::recorded_workflow::routes())
        .merge(crate::api::workflow_observation::routes())
        .merge(crate::api::attempt_history::routes())
        .merge(crate::api::netflow::routes())
        .merge(crate::api::run_streams::routes())
        .merge(crate::api::autoflow_runs::routes())
        .merge(crate::api::repos::routes())
        .merge(crate::api::issues_read::routes())
        .merge(crate::api::issues_discovery::routes())
        .merge(crate::api::forge_writes::routes())
        .merge(crate::api::issues_discussion::routes())
        .merge(crate::api::models::routes())
        .merge(crate::api::fs::routes())
        .merge(crate::api::host_info::routes())
        .merge(crate::api::hosts::routes())
        .merge(crate::api::skills::routes())
        .merge(crate::api::fleet::routes())
        .merge(crate::api::engagement_profiles::routes())
        .merge(crate::api::tools::routes())
        .merge(crate::api::workspace::routes())
        .merge(crate::api::scm::routes())
        .merge(crate::api::auth_status::routes())
        .merge(crate::api::cron::routes())
        .merge(crate::api::maintenance::routes())
        .merge(crate::api::managed_drain::routes());
    #[cfg(unix)]
    let router = router.merge(crate::api::session_approvals::routes());
    router
}

/// What `router_with` serves besides `/api/*` and `/healthz`.
pub struct RouterOpts {
    /// Serve the embedded web UI (the SPA fallback). `false` = `--no-web`:
    /// an unmatched path is a plain 404.
    pub web: bool,
    /// The `/mcp` endpoint's server. `None` = `--no-mcp`: `/mcp` is a JSON 404.
    pub mcp: Option<Arc<rupu_mcp::McpServer>>,
}

/// Build the control-plane router: the web UI and no MCP.
///
/// `token`: see [`router_with`].
pub fn router(state: AppState, token: Option<String>) -> Router {
    router_with(
        state,
        token,
        RouterOpts {
            web: true,
            mcp: None,
        },
    )
}

async fn mcp_off() -> crate::error::ApiError {
    crate::error::ApiError(
        axum::http::StatusCode::NOT_FOUND,
        "MCP is off (--no-mcp)".into(),
    )
}

/// Build the control-plane router.
///
/// `token`: when `Some`, every `/api/*` route and `/mcp` requires the token —
/// as `Authorization: Bearer <token>` or as the browser's token cookie, which
/// a page load with `?token=<token>` sets ([`crate::auth`]) — and otherwise
/// returns `401`. `/healthz`, the node WS endpoint (enrollment-token gated)
/// and the static UI / SPA fallback stay open: the pages hold no data, every
/// byte of it comes from `/api/*`.
pub fn router_with(state: AppState, token: Option<String>, opts: RouterOpts) -> Router {
    let loopback = state
        .bind
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback());
    let mcp = match opts.mcp {
        Some(server) => crate::mcp::endpoint::routes(server, loopback),
        // Mounted explicitly so the SPA fallback never answers `/mcp`.
        None => Router::new().route("/mcp", axum::routing::any(mcp_off)),
    };
    let api = api_routes().merge(mcp);

    let token = token.map(crate::auth::Token::new);
    let api = match &token {
        Some(t) => api.layer(from_fn_with_state(
            Arc::clone(t),
            crate::auth::require_token,
        )),
        None => api,
    };

    let app = Router::new()
        .route("/healthz", get(healthz))
        // Node WS endpoint sits OUTSIDE the bearer layer — it is token-gated
        // by the Hello frame's enrollment token, not the API bearer.  Mounting
        // it here (same level as /healthz) keeps it reachable even when a
        // bearer token is configured.
        .merge(crate::node::server::routes())
        .merge(api);
    // Registered routes above match first. Anything else is handled by the
    // embedded-UI fallback: an unmatched `/api` or `/api/*` path is a JSON
    // 404 (never the SPA — that made every missing endpoint look present
    // on an older CP), and every other path (incl. client-side routes like
    // `/runs/abc`) falls through to the embedded SPA. Without the web UI
    // (`--no-web`) every other path is a plain 404.
    let app = if opts.web {
        app.fallback(crate::embed::static_handler)
    } else {
        app.fallback(crate::embed::no_web_handler)
    };
    let app = match token {
        Some(t) => app.layer(from_fn_with_state(t, crate::auth::bootstrap_cookie)),
        None => app,
    };
    app.layer(axum::middleware::from_fn(
        crate::path_guard::reject_unsafe_segments,
    ))
    .layer(TraceLayer::new_for_http().on_failure(BodyFailures))
    .layer(from_fn(log_failed_responses))
    .with_state(state)
}

/// Logs every failed (5xx) response with its method, uri and latency as
/// fields of the line itself, so the route and `?host=` are named under any
/// log filter — tower-http's request span is DEBUG, which both `cp serve`'s
/// `info` and the default `warn` filter drop, and its default failure line
/// then carried only the status.
async fn log_failed_responses(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let started = std::time::Instant::now();
    let res = next.run(req).await;
    let status = res.status();
    if status.is_server_error() {
        let latency_ms = started.elapsed().as_millis();
        match failure_level(status) {
            Level::WARN => {
                tracing::warn!(%method, %uri, %status, latency_ms, "response failed")
            }
            _ => tracing::error!(%method, %uri, %status, latency_ms, "response failed"),
        }
    }
    res
}

/// The level a failed response is logged at. A 501 or a 502 is this
/// server's honest answer that the call can't be served from here — a
/// remote host that is down or too old, an adapter only `rupu cp serve`
/// installs (`docs/cp-api.md`'s status table) — a state the caller is told
/// and the web shows as offline or unavailable, not this server's fault: a
/// warning, beside the handler's own. Every other failure is this server's,
/// and stays an error.
fn failure_level(status: StatusCode) -> Level {
    if status == StatusCode::NOT_IMPLEMENTED || status == StatusCode::BAD_GATEWAY {
        Level::WARN
    } else {
        Level::ERROR
    }
}

/// tower-http's failure callback, kept for a response whose BODY failed
/// after its status went out (a stream or download whose source errored),
/// which [`log_failed_responses`] cannot see. A failed status is that
/// middleware's line, and is skipped here.
#[derive(Clone, Copy)]
struct BodyFailures;

impl OnFailure<ServerErrorsFailureClass> for BodyFailures {
    fn on_failure(
        &mut self,
        class: ServerErrorsFailureClass,
        latency: std::time::Duration,
        _span: &tracing::Span,
    ) {
        if let ServerErrorsFailureClass::Error(error) = class {
            let latency_ms = latency.as_millis();
            tracing::error!(error, latency_ms, "response body failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tracing_subscriber::prelude::*;

    #[derive(Clone)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
        type Writer = Captured;
        fn make_writer(&'a self) -> Captured {
            self.clone()
        }
    }

    /// Under the default `warn` filter a failed response still names its
    /// method and route; a 502 is a warning, a 500 an error, a 200 nothing.
    #[tokio::test]
    async fn a_failed_response_names_its_route_under_the_default_filter() {
        use axum::body::Body;
        use tower::ServiceExt as _;
        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new("warn"))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(Captured(Arc::clone(&buf))),
            );
        let _guard = tracing::subscriber::set_default(subscriber);
        let app = Router::new()
            .route("/api/down", get(|| async { StatusCode::BAD_GATEWAY }))
            .route(
                "/api/broken",
                get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route("/api/fine", get(|| async { StatusCode::OK }))
            .layer(TraceLayer::new_for_http().on_failure(BodyFailures))
            .layer(from_fn(log_failed_responses));
        for path in ["/api/down?host=h1", "/api/fine", "/api/broken"] {
            let req = Request::get(path).body(Body::empty()).unwrap();
            app.clone().oneshot(req).await.unwrap();
        }
        let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(
            lines[0].contains(" WARN ")
                && lines[0].contains(
                    "response failed method=GET uri=/api/down?host=h1 status=502 Bad Gateway"
                ),
            "{log}"
        );
        assert!(
            lines[1].contains("ERROR")
                && lines[1].contains(
                    "response failed method=GET uri=/api/broken status=500 Internal Server Error"
                ),
            "{log}"
        );
    }
}

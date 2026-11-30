//! The projects-area operator tools.

// In-process test server client, not rupu egress (see sse.rs).
#![allow(clippy::disallowed_methods)]

use super::mcp::{assert_required_args, call_tool, json_of, rpc, spawn_operator_with, text_of};
use serde_json::{json, Value};
use std::net::SocketAddr;

const WS: &str = "ws_proj1";

/// A project root with a README and a source file, registered as `WS`.
fn seed_project(global: &std::path::Path) {
    let root = global.join("proj-root");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("README.md"), "# hi\nsecond line\n").unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir_all(global.join("workspaces")).unwrap();
    std::fs::write(
        global.join("workspaces").join(format!("{WS}.toml")),
        format!(
            "id = \"{WS}\"\npath = \"{}\"\ncreated_at = \"2026-01-01T00:00:00Z\"\n",
            root.display()
        ),
    )
    .unwrap();
}

async fn http_get(addr: SocketAddr, path: &str) -> (u16, Value) {
    let r = reqwest::get(format!("http://{addr}{path}")).await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

fn is_error(r: &Value) -> bool {
    r["isError"] == json!(true)
}

#[tokio::test]
async fn projects_tools_are_listed_with_their_required_arguments() {
    let (addr, _tmp) = spawn_operator_with(|_| {}, None).await;
    let table: &[(&str, &[&str])] = &[
        ("projects.list", &[]),
        ("projects.get", &["ws_id"]),
        ("projects.scm", &["ws_id"]),
        ("projects.runs", &["ws_id"]),
        ("projects.sessions", &["ws_id"]),
        ("projects.start_session", &["ws_id"]),
        ("projects.session_start_receipt", &["ws_id", "creation_id"]),
        ("projects.workflow_history", &["id"]),
        ("projects.agents", &["ws_id"]),
        ("projects.workflows", &["ws_id"]),
        ("projects.autoflows", &["ws_id"]),
        ("projects.coverage", &["ws_id"]),
        ("projects.coverage_assessed", &["ws_id"]),
        ("projects.tree", &["ws_id"]),
        ("projects.source", &["ws_id"]),
        ("projects.files", &["ws_id"]),
    ];
    assert_required_args(addr, table).await;
}

#[tokio::test]
async fn project_scm_schema_preserves_optional_review_and_read_only_hints() {
    let (addr, _tmp) = spawn_operator_with(|_| {}, None).await;
    let listed = rpc(addr, "tools/list", json!({})).await;
    let tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "projects.scm")
        .unwrap();
    assert_eq!(
        tool["inputSchema"]["properties"]["include_review"]["type"],
        "boolean"
    );
    assert_eq!(
        tool["inputSchema"]["properties"]["include_review"]["default"],
        false
    );
    assert!(tool["inputSchema"]["properties"].get("host").is_some());
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["annotations"]["idempotentHint"], true);
    assert_eq!(tool["annotations"]["destructiveHint"], false);
    assert_eq!(tool["annotations"]["openWorldHint"], true);
}

#[tokio::test]
async fn project_scm_tool_forwards_review_opt_in_and_owning_host_guards() {
    let (addr, tmp) = spawn_operator_with(
        |global| {
            seed_project(global);
            let repo = git2::Repository::init(global.join("proj-root")).unwrap();
            repo.remote("origin", "https://github.com/example/project.git")
                .unwrap();
        },
        None,
    )
    .await;
    for include_review in [false, true] {
        let r = call_tool(
            addr,
            "projects.scm",
            json!({"ws_id": WS, "host": "local", "include_review": include_review}),
        )
        .await;
        assert!(!is_error(&r), "{r}");
        let mut got = json_of(&r);
        let (status, mut want) = http_get(
            addr,
            &format!("/api/projects/{WS}/scm?host=local&include_review={include_review}"),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(got["state"], "ready");
        assert!(got["observed_at"].is_string());
        got.as_object_mut().unwrap().remove("observed_at");
        want.as_object_mut().unwrap().remove("observed_at");
        assert_eq!(got, want);
        assert_eq!(
            got["pull_request"]["state"],
            if include_review {
                "unavailable"
            } else {
                "not_queried"
            }
        );
    }
    let remote = call_tool(
        addr,
        "projects.scm",
        json!({"ws_id": WS, "host": "elsewhere"}),
    )
    .await;
    assert!(is_error(&remote), "{remote}");
    assert!(text_of(&remote).starts_with("HTTP 501"), "{remote}");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("proj-root/README.md")).unwrap(),
        "# hi\nsecond line\n"
    );
}

#[tokio::test]
async fn projects_reads_answer_what_the_api_answers() {
    let (addr, _tmp) = spawn_operator_with(seed_project, None).await;
    let cases: &[(&str, Value, String)] = &[
        ("projects.list", json!({}), "/api/projects".into()),
        (
            "projects.get",
            json!({"ws_id": WS}),
            format!("/api/projects/{WS}"),
        ),
        (
            "projects.runs",
            json!({"ws_id": WS, "limit": 5}),
            format!("/api/projects/{WS}/runs?limit=5"),
        ),
        (
            "projects.sessions",
            json!({"ws_id": WS}),
            format!("/api/projects/{WS}/sessions"),
        ),
        (
            "projects.agents",
            json!({"ws_id": WS}),
            format!("/api/projects/{WS}/agents"),
        ),
        (
            "projects.coverage_assessed",
            json!({"ws_id": WS}),
            format!("/api/projects/{WS}/coverage/assessed"),
        ),
        (
            "projects.tree",
            json!({"ws_id": WS, "path": "src"}),
            format!("/api/projects/{WS}/tree?path=src"),
        ),
        (
            "projects.files",
            json!({"ws_id": WS}),
            format!("/api/projects/{WS}/files"),
        ),
    ];
    for (tool, args, path) in cases {
        let r = call_tool(addr, tool, args.clone()).await;
        let (status, want) = http_get(addr, path).await;
        assert_eq!(status, 200, "{tool}: {path}");
        assert!(!is_error(&r), "{tool}: {r}");
        assert_eq!(json_of(&r), want, "{tool}");
    }
    let r = call_tool(addr, "projects.list", json!({})).await;
    assert_eq!(json_of(&r)[0]["ws_id"], WS);
}

#[tokio::test]
async fn projects_source_returns_file_lines_as_json() {
    let (addr, _tmp) = spawn_operator_with(seed_project, None).await;
    let r = call_tool(
        addr,
        "projects.source",
        json!({"ws_id": WS, "path": "README.md"}),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    let got = json_of(&r);
    assert_eq!(got["available"], true);
    assert_eq!(got["path"], "README.md");
    assert_eq!(got["totalLines"], 2);
    assert_eq!(got["lines"][0], json!({"n": 1, "text": "# hi"}));
    assert_eq!(got["lines"][1]["text"], "second line");
    let (_, want) = http_get(addr, &format!("/api/projects/{WS}/source?path=README.md")).await;
    assert_eq!(got, want);
}

#[tokio::test]
async fn an_unknown_project_is_an_error() {
    let (addr, _tmp) = spawn_operator_with(|_| {}, None).await;
    let r = call_tool(addr, "projects.get", json!({"ws_id": "ws_nope"})).await;
    assert!(is_error(&r), "{r}");
}

#[tokio::test]
async fn workflow_history_syntax_tool_matches_http_and_exposes_explicit_mode() {
    let (addr, _tmp) = spawn_operator_with(seed_project, None).await;
    let listed = rpc(addr, "tools/list", json!({})).await;
    let tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "projects.workflow_history")
        .unwrap();
    assert!(tool["inputSchema"]["properties"]
        .get("query_mode")
        .is_some());
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    let result = call_tool(
        addr,
        "projects.workflow_history",
        json!({"id":WS,"query_mode":"syntax","q":"status:completed"}),
    )
    .await;
    assert!(!is_error(&result), "{result}");
    let (status, expected) = http_get(
        addr,
        &format!("/api/projects/{WS}/workflow-history?query_mode=syntax&q=status%3Acompleted"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_of(&result), expected);
    assert_eq!(expected["query_mode"], "syntax");
    assert_eq!(expected["q"], "status:completed");
}

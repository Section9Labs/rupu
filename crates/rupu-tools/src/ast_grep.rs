//! `ast_grep` tool — structural (syntax-tree) code search. Delegates
//! to the `ast-grep` binary if available, falling back to a clear
//! error otherwise.
//!
//! Why ast-grep: tree-sitter-backed pattern matching across 20+
//! languages via one binary. Reimplementing tree-sitter in-process
//! would be a large dependency surface for a capability the binary
//! already provides — this mirrors the `grep` tool's `rg` wrapper.
//!
//! Binary name is `ast-grep` only. We do NOT fall back to the `sg`
//! alias: it collides with a system tool on macOS.
//!
//! Exit-code semantics: unlike ripgrep, ast-grep's exit code alone does
//! not distinguish success from failure — a nonexistent `path` exits 1
//! and a malformed `pattern` exits 0, each writing a diagnostic to
//! stderr, while a legitimate match/no-match run leaves stderr empty.
//! So we surface ANY non-empty stderr as `error`, on every exit code;
//! otherwise 0/1 are success and 2+ is a generic failure. This keeps a
//! bad path/pattern from being silently reported as "no matches".

use crate::coverage_emit::{attribution_from, emit};
use crate::descriptor::{Effect, ToolDescriptor};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use chrono::Utc;
use rupu_coverage::FileTouchEvent;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Instant;

/// Cap on how many matches ride in the structured payload (transcript-size guard).
const MAX_STRUCTURED_MATCHES: usize = 200;

/// Map a byte offset within `text` to a char (Unicode-scalar) index.
/// Returns None if the byte offset isn't a char boundary/in range.
fn byte_to_char_idx(text: &str, byte_off: usize) -> Option<usize> {
    if byte_off == text.len() {
        return Some(text.chars().count());
    }
    text.char_indices().position(|(b, _)| b == byte_off)
}

/// Build the `textOffset` {start,end} (char indices into the match `text`)
/// for a metavar node, from absolute byte offsets. Returns None if either
/// endpoint can't be mapped.
fn text_offset(match_text: &str, match_byte_start: u64, node: &Value) -> Option<serde_json::Value> {
    let bo = node.get("range")?.get("byteOffset")?;
    let ns = bo.get("start")?.as_u64()?;
    let ne = bo.get("end")?.as_u64()?;
    let rel_s = ns.checked_sub(match_byte_start)? as usize;
    let rel_e = ne.checked_sub(match_byte_start)? as usize;
    let cs = byte_to_char_idx(match_text, rel_s)?;
    let ce = byte_to_char_idx(match_text, rel_e)?;
    Some(serde_json::json!({ "start": cs, "end": ce }))
}

/// Convert one metavar node ({text, range}) into {text, textOffset?}.
fn metavar_binding(match_text: &str, match_byte_start: u64, node: &Value) -> serde_json::Value {
    let text = node.get("text").and_then(Value::as_str).unwrap_or("");
    let mut obj = serde_json::json!({ "text": text });
    if let Some(off) = text_offset(match_text, match_byte_start, node) {
        obj["textOffset"] = off;
    }
    obj
}

#[derive(Deserialize)]
struct Input {
    /// Structural pattern in ast-grep syntax. Metavariables: `$VAR`
    /// matches one named node, `$$$` matches zero or more nodes.
    pattern: String,
    /// Grammar to parse the pattern and target files with (e.g. `rust`,
    /// `python`, `typescript`). Required — a pattern is ambiguous
    /// without a grammar.
    lang: String,
    /// Optional sub-path within the workspace; defaults to workspace
    /// root.
    #[serde(default)]
    path: Option<String>,
}

/// Workspace-scoped structural search that delegates to `ast-grep`.
#[derive(Debug, Default, Clone)]
pub struct AstGrepTool;

/// This tool's descriptor.
pub static DESCRIPTOR: ToolDescriptor = ToolDescriptor {
    name: "ast_grep",
    aliases: &[],
    effect: Effect::Read,
    needs: &[],
    uses: &[],
    wildcard: true,
    description: "Search the workspace by code STRUCTURE (syntax tree), not text, using ast-grep. \
Provide a `pattern` in ast-grep syntax and a `lang` (rust, python, typescript, go, …). \
Metavariables: `$VAR` matches one named node, `$$$` matches zero or more nodes. \
Example: pattern `impl $T for $S` with lang `rust` finds trait impls; \
pattern `async fn $NAME($$$) -> Result<$$$>` finds async fns returning Result. \
Output is `path:line:col: match` lines (1-based, workspace-relative). \
Prefer this over `grep` when you want syntactic matches (call sites, impls, \
signatures) instead of regex over raw text. `path` is relative to the workspace; \
an absolute `path` is allowed only inside a skill's base directory (`skills.load` \
returns it). Returns empty stdout (not an error) when there are no matches.",
    input_schema: descriptor_schema,
};

fn descriptor_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "pattern": {
                "type": "string",
                "description": "Structural pattern in ast-grep syntax. Metavariables: `$VAR` = one node, `$$$` = zero-or-more nodes. Example: `impl $T for $S`."
            },
            "lang": {
                "type": "string",
                "description": "Language grammar to parse with, e.g. `rust`, `python`, `typescript`, `go`, `javascript`, `java`, `c`, `cpp`. Required."
            },
            "path": {
                "type": "string",
                "description": "Optional sub-path within the workspace to restrict the search. Defaults to the whole workspace."
            }
        },
        "required": ["pattern", "lang"]
    })
}

#[async_trait]
impl Tool for AstGrepTool {
    fn descriptor(&self) -> &'static ToolDescriptor {
        &DESCRIPTOR
    }

    async fn invoke(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let started = Instant::now();
        let i: Input =
            serde_json::from_value(input).map_err(|e| ToolError::InvalidInput(e.to_string()))?;

        let ast_grep = match which::which("ast-grep") {
            Ok(p) => p,
            Err(_) => {
                return Ok(ToolOutput {
                    stdout: String::new(),
                    error: Some(
                        "ast-grep not found; install with 'brew install ast-grep' or 'cargo install ast-grep'".into(),
                    ),
                    duration_ms: started.elapsed().as_millis() as u64,
                    derived: None,
                    structured: None,
                });
            }
        };

        let search_path = i
            .path
            .as_deref()
            .map(|p| ctx.workspace.path.join(p))
            .unwrap_or_else(|| ctx.workspace.path.clone());
        // Containment: `join` replaces the base for an absolute argument and
        // does not normalize `..`, so an agent-supplied path can leave the
        // workspace. Same guard the write tools use (ISSUES.md I-22), widened
        // to the run's read roots.
        let roots = crate::path_scope::Roots::of(&ctx.workspace);
        let Some(resolved) = roots.readable(&search_path) else {
            return Ok(ToolOutput {
                stdout: String::new(),
                error: Some(format!(
                    "path {} escapes workspace",
                    i.path.as_deref().unwrap_or(".")
                )),
                duration_ms: started.elapsed().as_millis() as u64,
                derived: None,
                structured: None,
            });
        };

        let mut command = crate::command_process::command(ast_grep);
        ctx.services
            .subprocess_environment
            .apply(command.as_std_mut(), &ctx.identity.run_id)
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        command
            .arg("run")
            .arg("--pattern")
            .arg(&i.pattern)
            .arg("--lang")
            .arg(&i.lang)
            .arg("--json=stream")
            .arg(&resolved)
            .current_dir(&ctx.workspace.path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = crate::command_process::spawn(&mut command)
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let out = child
            .output()
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;

        let raw_stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

        // ast-grep exit code: 0 = matches, 1 = no matches (success), 2+ = error.
        // BUT a bad `path` exits 1 and a malformed `pattern` exits 0 — both write a
        // diagnostic to stderr while a legitimate run leaves stderr empty. So treat
        // any non-empty stderr as a real error regardless of exit code, else the
        // failure is silently reported as "no matches".
        let trimmed_stderr = stderr.trim();
        let error = if !trimmed_stderr.is_empty() {
            Some(stderr)
        } else if matches!(out.status.code(), Some(0) | Some(1)) {
            None
        } else {
            Some("ast-grep failed".into())
        };

        // On success, parse the JSON-Lines stream into compact
        // `path:line:col: <first line of match>` output and per-file
        // coverage events. `--json=stream` emits one JSON object per
        // match; line/column are 0-based, so we add 1.
        let mut stdout = String::new();
        // (declared before the `if error.is_none()` block so it's in scope at the end)
        let mut structured: Option<serde_json::Value> = None;
        // A non-empty stderr suppresses match output by design (fail-loud): we
        // prefer surfacing the diagnostic over returning partial results.
        if error.is_none() {
            let mut by_file: BTreeMap<String, Vec<u32>> = BTreeMap::new();
            let mut matches_json: Vec<serde_json::Value> = Vec::new();
            let mut total_matches: usize = 0;
            let mut files_seen: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            for raw_line in raw_stdout.lines() {
                let obj: Value = match serde_json::from_str(raw_line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let raw_path = obj.get("file").and_then(Value::as_str).unwrap_or("");
                if raw_path.is_empty() {
                    continue;
                }
                let raw_path = &crate::path_scope::as_given(raw_path, &resolved, &search_path);
                let start = obj.get("range").and_then(|r| r.get("start"));
                let line0 = start.and_then(|s| s.get("line")).and_then(Value::as_u64);
                let col0 = start.and_then(|s| s.get("column")).and_then(Value::as_u64);
                let (Some(line0), Some(col0)) = (line0, col0) else {
                    continue;
                };
                let line = (line0 as u32) + 1;
                let col = (col0 as u32) + 1;

                // First line of the (possibly multi-line) matched text.
                let snippet = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("");

                // Make the path workspace-relative if possible.
                let rel_path = std::path::Path::new(raw_path)
                    .strip_prefix(&ctx.workspace.path)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| raw_path.to_string());

                stdout.push_str(&format!("{rel_path}:{line}:{col}: {snippet}\n"));
                by_file.entry(rel_path.clone()).or_default().push(line);

                total_matches += 1;
                files_seen.insert(rel_path.clone());
                if matches_json.len() < MAX_STRUCTURED_MATCHES {
                    let end = obj.get("range").and_then(|r| r.get("end"));
                    let end_line = end
                        .and_then(|e| e.get("line"))
                        .and_then(Value::as_u64)
                        .unwrap_or(line0)
                        + 1;
                    let end_col = end
                        .and_then(|e| e.get("column"))
                        .and_then(Value::as_u64)
                        .unwrap_or(col0)
                        + 1;
                    let full_text = obj.get("text").and_then(Value::as_str).unwrap_or("");
                    let match_byte_start = obj
                        .get("range")
                        .and_then(|r| r.get("byteOffset"))
                        .and_then(|b| b.get("start"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);

                    let mv = obj.get("metaVariables");
                    let mut single = serde_json::Map::new();
                    if let Some(s) = mv.and_then(|m| m.get("single")).and_then(Value::as_object) {
                        for (name, node) in s {
                            single.insert(
                                name.clone(),
                                metavar_binding(full_text, match_byte_start, node),
                            );
                        }
                    }
                    let mut multi = serde_json::Map::new();
                    if let Some(s) = mv.and_then(|m| m.get("multi")).and_then(Value::as_object) {
                        for (name, arr) in s {
                            let items: Vec<serde_json::Value> = arr
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .map(|node| {
                                            metavar_binding(full_text, match_byte_start, node)
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            multi.insert(name.clone(), serde_json::Value::Array(items));
                        }
                    }

                    matches_json.push(serde_json::json!({
                        "file": rel_path,
                        "range": { "startLine": line, "startCol": col, "endLine": end_line, "endCol": end_col },
                        "text": full_text,
                        "metaVars": { "single": single, "multi": multi },
                    }));
                }
            }

            for (path, matched_lines) in by_file {
                if !roots.is_target(&ctx.workspace.path.join(&path)) {
                    continue;
                }
                let match_count = matched_lines.len() as u32;
                emit(
                    ctx,
                    FileTouchEvent::Grep {
                        path,
                        pattern: i.pattern.clone(),
                        match_count,
                        matched_lines,
                        tool: "ast_grep".to_string(),
                        attribution: attribution_from(ctx),
                        at: Utc::now(),
                    },
                )
                .await;
            }

            structured = Some(serde_json::json!({
                "tool": "ast_grep",
                "pattern": i.pattern,
                "lang": i.lang,
                "matchCount": total_matches,
                "fileCount": files_seen.len(),
                "truncated": total_matches > matches_json.len(),
                "matches": matches_json,
            }));
        }

        Ok(ToolOutput {
            stdout,
            error,
            duration_ms: started.elapsed().as_millis() as u64,
            derived: None,
            structured,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolContext;

    fn ctx_in(dir: &std::path::Path) -> ToolContext {
        ToolContext::in_workspace(dir)
    }

    fn ast_grep_available() -> bool {
        which::which("ast-grep").is_ok()
    }

    #[tokio::test]
    async fn supervised_search_with_no_matches_remains_successful() {
        if !ast_grep_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("in.rs"), "fn present() {}\n").unwrap();
        let out = AstGrepTool
            .invoke(
                serde_json::json!({ "pattern": "fn absent() {}", "lang": "rust" }),
                &ctx_in(dir.path()),
            )
            .await
            .unwrap();
        assert!(out.error.is_none(), "{:?}", out.error);
        assert!(out.stdout.is_empty());
    }

    #[tokio::test]
    async fn an_absolute_path_is_refused() {
        if !ast_grep_available() {
            eprintln!("skipping: ast-grep not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("in.rs"), "fn needle() {}\n").unwrap();
        let out = AstGrepTool
            .invoke(
                serde_json::json!({ "pattern": "fn needle()", "lang": "rust", "path": "/etc" }),
                &ctx_in(dir.path()),
            )
            .await
            .unwrap();
        assert!(
            out.error
                .as_deref()
                .unwrap_or_default()
                .contains("escapes workspace"),
            "absolute path must be refused, got: {:?} / {}",
            out.error,
            out.stdout
        );
    }

    #[tokio::test]
    async fn a_parent_traversal_is_refused() {
        if !ast_grep_available() {
            eprintln!("skipping: ast-grep not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("work");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(dir.path().join("outside.rs"), "fn needle() {}\n").unwrap();
        let out = AstGrepTool
            .invoke(
                serde_json::json!({ "pattern": "fn needle()", "lang": "rust", "path": "../" }),
                &ctx_in(&inner),
            )
            .await
            .unwrap();
        assert!(
            out.error
                .as_deref()
                .unwrap_or_default()
                .contains("escapes workspace"),
            "got: {:?} / {}",
            out.error,
            out.stdout
        );
        assert!(
            !out.stdout.contains("outside.rs"),
            "refusal must not leak results from outside the workspace: {}",
            out.stdout
        );
    }

    #[tokio::test]
    async fn an_in_workspace_path_still_searches() {
        if !ast_grep_available() {
            eprintln!("skipping: ast-grep not on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("src");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.rs"), "fn needle() {}\n").unwrap();
        let out = AstGrepTool
            .invoke(
                serde_json::json!({ "pattern": "fn needle() {}", "lang": "rust", "path": "src" }),
                &ctx_in(dir.path()),
            )
            .await
            .unwrap();
        assert!(
            out.stdout.contains("a.rs"),
            "in-workspace search broke: {}",
            out.stdout
        );
    }
}

//! `grep` tool — delegates to the `rg` binary if available, falling
//! back to a clear error otherwise.
//!
//! Why ripgrep: gitignore-aware, fast, and every developer's machine
//! has it. Reimplementing in v0 would be over-engineered for the
//! surface area we need.
//!
//! Exit-code semantics: ripgrep returns 0 on matches, 1 on no
//! matches (NOT an error), and 2+ on real failure. We treat 0 and 1
//! as success; anything else surfaces stderr in `error`.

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

#[derive(Deserialize)]
struct Input {
    pattern: String,
    /// Optional sub-path within the workspace; defaults to workspace
    /// root.
    #[serde(default)]
    path: Option<String>,
}

/// Workspace-scoped grep that delegates to `rg`.
#[derive(Debug, Default, Clone)]
pub struct GrepTool;

/// This tool's descriptor.
pub static DESCRIPTOR: ToolDescriptor = ToolDescriptor {
    name: "grep",
    aliases: &[],
    effect: Effect::Read,
    needs: &[],
    uses: &[],
    wildcard: true,
    description: "Search the workspace for a pattern using ripgrep. Output is `path:line:match` lines, gitignore-aware. Use this to locate symbols, callers, or any text across the workspace. `path` is relative to the workspace; an absolute `path` is allowed only inside a skill's base directory (`skills.load` returns it). Returns empty stdout (not an error) when there are no matches.",
    input_schema: descriptor_schema,
};

fn descriptor_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "pattern": {
                "type": "string",
                "description": "Regex pattern to search for. Ripgrep's default regex syntax (similar to PCRE)."
            },
            "path": {
                "type": "string",
                "description": "Optional sub-path within the workspace to restrict the search. Defaults to the whole workspace."
            }
        },
        "required": ["pattern"]
    })
}

#[async_trait]
impl Tool for GrepTool {
    fn descriptor(&self) -> &'static ToolDescriptor {
        &DESCRIPTOR
    }

    async fn invoke(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let started = Instant::now();
        let i: Input =
            serde_json::from_value(input).map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let rg = which::which("rg")
            .map_err(|_| ToolError::Execution("`rg` (ripgrep) not found in PATH".into()))?;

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

        let mut command = crate::command_process::command(rg);
        ctx.services
            .subprocess_environment
            .apply(command.as_std_mut(), &ctx.identity.run_id)
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        command
            .arg("--with-filename")
            .arg("--line-number")
            .arg("--no-heading")
            .arg(&i.pattern)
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

        // rg prints each path under the one it searched: spell it as asked.
        let stdout: String = String::from_utf8_lossy(&out.stdout)
            .split_inclusive('\n')
            .map(|line| crate::path_scope::as_given(line, &resolved, &search_path))
            .collect();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

        // ripgrep exit code: 0 = matches, 1 = no matches (success), 2+ = error
        let error = match out.status.code() {
            Some(0) | Some(1) => None,
            _ => Some(if stderr.is_empty() {
                "rg failed".into()
            } else {
                stderr
            }),
        };

        // Emit one FileTouchEvent per matched file on success paths.
        // rg output format with --with-filename --line-number --no-heading:
        //   /abs/path/to/file.rs:42:matched content here
        if error.is_none() {
            let mut by_file: BTreeMap<String, Vec<u32>> = BTreeMap::new();
            for line in stdout.lines() {
                // Split into at most 3 parts: path, linenum, content
                let mut parts = line.splitn(3, ':');
                let raw_path = parts.next().unwrap_or("");
                let linenum_str = parts.next().unwrap_or("");
                if let Ok(linenum) = linenum_str.parse::<u32>() {
                    // Make the path workspace-relative if possible.
                    let rel_path = std::path::Path::new(raw_path)
                        .strip_prefix(&ctx.workspace.path)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| raw_path.to_string());
                    by_file.entry(rel_path).or_default().push(linenum);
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
                        tool: "grep".to_string(),
                        attribution: attribution_from(ctx),
                        at: Utc::now(),
                    },
                )
                .await;
            }
        }

        Ok(ToolOutput {
            stdout,
            error,
            duration_ms: started.elapsed().as_millis() as u64,
            derived: None,
            structured: None,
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

    #[tokio::test]
    async fn supervised_search_with_no_matches_remains_successful() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("in.txt"), "present\n").unwrap();
        let out = GrepTool
            .invoke(
                serde_json::json!({ "pattern": "absent" }),
                &ctx_in(dir.path()),
            )
            .await
            .unwrap();
        assert!(out.error.is_none(), "{:?}", out.error);
        assert!(out.stdout.is_empty());
    }

    #[tokio::test]
    async fn an_absolute_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("in.txt"), "needle\n").unwrap();
        let out = GrepTool
            .invoke(
                serde_json::json!({ "pattern": "needle", "path": "/etc" }),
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
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("work");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(dir.path().join("outside.txt"), "needle\n").unwrap();
        let out = GrepTool
            .invoke(
                serde_json::json!({ "pattern": "needle", "path": "../" }),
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
            !out.stdout.contains("outside.txt"),
            "refusal must not leak results from outside the workspace: {}",
            out.stdout
        );
    }

    #[tokio::test]
    async fn an_in_workspace_path_still_searches() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("src");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), "needle\n").unwrap();
        let out = GrepTool
            .invoke(
                serde_json::json!({ "pattern": "needle", "path": "src" }),
                &ctx_in(dir.path()),
            )
            .await
            .unwrap();
        assert!(
            out.stdout.contains("a.txt"),
            "in-workspace search broke: {}",
            out.stdout
        );
    }
}

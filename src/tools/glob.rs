//! `glob`: find files and directories by glob pattern.
//!
//! Walks with the `ignore` crate so results respect `.gitignore`, skip hidden
//! entries (unless the pattern targets them) and never enter `.git`.

use crate::tools::path::resolve_project_path;
use crate::tools::types::{Tool, ToolCall, ToolResult};
use crate::tools::walk::{walk_builder, WalkOptions};
use anyhow::Result;
use globset::GlobBuilder;
use log::debug;
use serde_json::json;
use std::path::{Component, Path};
use tokio::task;

const DEFAULT_MAX_RESULTS: usize = 1000;
const MAX_RESULTS_CAP: usize = 10_000;

/// Normalize a user pattern into one relative to the base path, or explain why it can't be.
fn normalize_pattern(pattern: &str) -> Result<String, String> {
    let trimmed = pattern.trim();
    let trimmed = if trimmed.is_empty() { "*" } else { trimmed };
    let path = Path::new(trimmed);
    if path.is_absolute() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(
            "Pattern must be relative to base_path (use base_path to choose the directory)"
                .to_string(),
        );
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Path traversal ('..') is not allowed in patterns".to_string());
    }
    let mut normalized = trimmed.replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    Ok(normalized)
}

/// Depth limit implied by the pattern: unlimited if it contains `**`,
/// otherwise the number of path segments.
fn pattern_depth(pattern: &str) -> Option<usize> {
    if pattern.contains("**") {
        None
    } else {
        Some(pattern.split('/').filter(|s| !s.is_empty()).count().max(1))
    }
}

/// Whether the pattern explicitly targets a hidden path segment (e.g. `.github/**`).
fn pattern_targets_hidden(pattern: &str) -> bool {
    pattern
        .split('/')
        .any(|segment| segment.starts_with('.') && segment != "." && segment != "..")
}

pub async fn glob_files(call: &ToolCall) -> Result<ToolResult> {
    let pattern = call
        .arguments
        .get("pattern")
        .and_then(|v| v.as_str())
        .unwrap_or("*");

    let base_path = call
        .arguments
        .get("base_path")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(".");

    let include_hidden = call
        .arguments
        .get("include_hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let no_ignore = call
        .arguments
        .get("no_ignore")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_results = call
        .arguments
        .get("max_results")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .min(MAX_RESULTS_CAP);

    debug!(
        "TOOL CALL: glob_files(pattern='{}', base_path='{}')",
        pattern, base_path
    );

    let tool_use_id = call.id.clone();
    let error = |content: String| ToolResult {
        tool_use_id: tool_use_id.clone(),
        content,
        is_error: true,
    };

    let absolute_base_path = match resolve_project_path(base_path) {
        Ok(path) => path,
        Err(e) => return Ok(error(format!("Invalid base_path for glob: {}", e))),
    };

    let normalized = match normalize_pattern(pattern) {
        Ok(p) => p,
        Err(e) => return Ok(error(format!("Invalid glob pattern '{}': {}", pattern, e))),
    };

    let matcher = match GlobBuilder::new(&normalized)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
    {
        Ok(glob) => glob.compile_matcher(),
        Err(e) => return Ok(error(format!("Invalid glob pattern '{}': {}", pattern, e))),
    };

    let opts = WalkOptions {
        include_hidden: include_hidden || pattern_targets_hidden(&normalized),
        no_ignore,
        max_depth: pattern_depth(&normalized),
    };

    let base = absolute_base_path.clone();
    let walk_result = task::spawn_blocking(move || {
        let mut items = Vec::new();
        let mut truncated = false;
        for entry in walk_builder(&base, opts).build() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    debug!("Error processing glob entry: {}", e);
                    continue;
                }
            };
            if entry.depth() == 0 {
                continue;
            }
            let relative = match entry.path().strip_prefix(&base) {
                Ok(rel) => rel,
                Err(_) => continue,
            };
            if !matcher.is_match(relative) {
                continue;
            }
            if items.len() >= max_results {
                truncated = true;
                break;
            }
            let path_str = entry.path().display().to_string();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                items.push(format!("📁 {}/", path_str));
            } else {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                items.push(format!("📄 {} ({} bytes)", path_str, size));
            }
        }
        (items, truncated)
    })
    .await;

    let (mut items, truncated) = match walk_result {
        Ok(result) => result,
        Err(e) => return Ok(error(format!("Glob task failed: {}", e))),
    };

    let mut result = format!("Files matching pattern '{}':\n", pattern);
    if items.is_empty() {
        result.push_str("No files found matching the pattern.");
    } else {
        items.sort();
        let count = items.len();
        result.push_str(&items.join("\n"));
        result.push_str(&format!("\n\nTotal: {} items found", count));
        if truncated {
            result.push_str(&format!(
                " (truncated at {}; narrow the pattern or raise max_results)",
                max_results
            ));
        }
    }

    Ok(ToolResult {
        tool_use_id,
        content: result,
        is_error: false,
    })
}

pub fn glob_files_sync(
    call: ToolCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult>> + Send>> {
    Box::pin(async move { glob_files(&call).await })
}

pub fn create_glob_tool() -> Tool {
    Tool {
        name: "glob".to_string(),
        description: "Find files and directories using glob patterns (read-only). Respects \
            .gitignore and skips hidden entries unless the pattern names them (e.g. '.github/**')."
            .to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern relative to base_path (e.g., '*.rs', '**/*.txt', 'src/**/*.json'). '*' does not cross '/'; use '**' to recurse."
                },
                "base_path": {
                    "type": "string",
                    "description": "Base directory to search from (default: current directory)"
                },
                "include_hidden": {
                    "type": "boolean",
                    "description": "Include hidden files and directories (default: false; .git is always skipped)"
                },
                "no_ignore": {
                    "type": "boolean",
                    "description": "Don't respect .gitignore/.ignore files (default: false)"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of entries to return (default 1000)"
                }
            }
        }),
        handler: Box::new(glob_files_sync),
        metadata: None,
    }
}

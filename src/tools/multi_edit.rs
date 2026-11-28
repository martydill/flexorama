//! MultiEdit: several find-and-replace edits to one file, applied atomically.
//!
//! Edits are applied in order to an in-memory copy of the file; each edit sees
//! the result of the ones before it. If any edit fails (text not found, an
//! ambiguous match, an empty `old_text`), nothing is written.

use crate::security::FileSecurityManager;
use crate::tools::diff::format_diff;
use crate::tools::edit_file::{detect_line_ending, normalize_line_endings};
use crate::tools::path::resolve_project_path;
use crate::tools::security_utils::check_file_security;
use crate::tools::types::{Tool, ToolCall, ToolResult};
use anyhow::Result;
use log::debug;
use serde_json::{json, Value};
use tokio::fs;

#[derive(Debug, Clone, PartialEq)]
pub struct EditSpec {
    pub old_text: String,
    pub new_text: String,
    pub replace_all: bool,
}

fn parse_edits(value: &Value) -> Result<Vec<EditSpec>, String> {
    let arr = value
        .as_array()
        .ok_or_else(|| "'edits' must be an array of {old_text, new_text} objects".to_string())?;
    if arr.is_empty() {
        return Err("'edits' must contain at least one edit".to_string());
    }
    arr.iter()
        .enumerate()
        .map(|(i, e)| {
            let field = |name: &str| {
                e.get(name)
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .ok_or_else(|| format!("edit {} is missing string field '{}'", i + 1, name))
            };
            Ok(EditSpec {
                old_text: field("old_text")?,
                new_text: field("new_text")?,
                replace_all: e
                    .get("replace_all")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            })
        })
        .collect()
}

/// Apply `edits` in sequence to `content`. Returns the new content, or a
/// message naming the first edit that failed.
pub fn apply_edits(content: &str, edits: &[EditSpec]) -> Result<String, String> {
    let line_ending = detect_line_ending(content).to_string();
    let mut current = content.to_string();

    for (i, edit) in edits.iter().enumerate() {
        let n = i + 1;
        let old = normalize_line_endings(&edit.old_text, &line_ending);
        let new = normalize_line_endings(&edit.new_text, &line_ending);

        if old.is_empty() {
            return Err(format!("edit {}: old_text must not be empty", n));
        }
        if old == new {
            return Err(format!("edit {}: old_text and new_text are identical", n));
        }
        let occurrences = current.matches(old.as_str()).count();
        if occurrences == 0 {
            return Err(format!(
                "edit {}: old_text not found (after applying edits 1..{}): {}",
                n, i, old
            ));
        }
        if occurrences > 1 && !edit.replace_all {
            return Err(format!(
                "edit {}: old_text matches {} locations. Include more surrounding context so it matches exactly once, or set replace_all to true for this edit.",
                n, occurrences
            ));
        }
        current = current.replace(&old, &new);
    }

    Ok(current)
}

pub async fn multi_edit(
    call: &ToolCall,
    file_security_manager: &mut FileSecurityManager,
    yolo_mode: bool,
) -> Result<ToolResult> {
    let path = extract_string_arg!(call, "path");
    let tool_use_id = call.id.clone();
    let error = |content: String| ToolResult {
        tool_use_id: call.id.clone(),
        content,
        is_error: true,
    };

    let edits = match call.arguments.get("edits").map(parse_edits) {
        Some(Ok(edits)) => edits,
        Some(Err(e)) => return Ok(error(format!("Invalid MultiEdit arguments: {}", e))),
        None => return Ok(error("Missing 'edits' argument".to_string())),
    };

    debug!("TOOL CALL: MultiEdit('{}', {} edits)", path, edits.len());

    let absolute_path = match resolve_project_path(path) {
        Ok(path) => path,
        Err(e) => return Ok(error(format!("Invalid path for MultiEdit: {}", e))),
    };

    if let Some(result) = check_file_security(
        "Edit",
        &absolute_path,
        tool_use_id.clone(),
        file_security_manager,
        yolo_mode,
    )
    .await?
    {
        return Ok(result);
    }

    let original = match fs::read_to_string(&absolute_path).await {
        Ok(c) => c,
        Err(e) => {
            return Ok(error(format!(
                "Error reading file '{}': {}",
                absolute_path.display(),
                e
            )))
        }
    };

    let updated = match apply_edits(&original, &edits) {
        Ok(updated) => updated,
        Err(e) => {
            return Ok(error(format!(
                "MultiEdit failed, no changes were made to '{}': {}",
                absolute_path.display(),
                e
            )))
        }
    };

    let diff_output = format_diff(&absolute_path.display().to_string(), &original, &updated);
    match fs::write(&absolute_path, &updated).await {
        Ok(_) => Ok(ToolResult {
            tool_use_id,
            content: format!(
                "Successfully applied {} edit(s) to file: {}\n\n{}",
                edits.len(),
                absolute_path.display(),
                diff_output
            ),
            is_error: false,
        }),
        Err(e) => Ok(error(format!(
            "Error writing to file '{}': {}",
            absolute_path.display(),
            e
        ))),
    }
}

pub fn multi_edit_sync(
    call: ToolCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult>> + Send>> {
    Box::pin(async move {
        let mut file_security_manager =
            crate::security::FileSecurityManager::new(crate::security::FileSecurity::default());
        multi_edit(&call, &mut file_security_manager, false).await
    })
}

pub fn multi_edit_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Path to the file to edit"
            },
            "edits": {
                "type": "array",
                "description": "Edits applied in order; each sees the result of the previous ones. If any edit fails, none are applied.",
                "items": {
                    "type": "object",
                    "properties": {
                        "old_text": { "type": "string", "description": "Text to replace" },
                        "new_text": { "type": "string", "description": "Replacement text" },
                        "replace_all": {
                            "type": "boolean",
                            "description": "Replace every occurrence (default false). When false, old_text must match exactly once."
                        }
                    },
                    "required": ["old_text", "new_text"]
                },
                "minItems": 1
            }
        },
        "required": ["path", "edits"]
    })
}

pub const MULTI_EDIT_DESCRIPTION: &str = "Make several find-and-replace edits to one file in a single call. Edits are applied in order and atomically: if any edit fails, the file is left unchanged. Prefer this over repeated Edit calls on the same file.";

pub fn create_multi_edit_tool(
    file_security_manager: std::sync::Arc<tokio::sync::RwLock<FileSecurityManager>>,
    yolo_mode: bool,
) -> Tool {
    Tool {
        name: "MultiEdit".to_string(),
        description: if yolo_mode {
            format!(
                "{} (YOLO MODE - no security checks)",
                MULTI_EDIT_DESCRIPTION
            )
        } else {
            MULTI_EDIT_DESCRIPTION.to_string()
        },
        input_schema: multi_edit_schema(),
        handler: Box::new(move |call: ToolCall| {
            let file_security_manager = file_security_manager.clone();
            Box::pin(async move {
                let mut manager = file_security_manager.write().await;
                multi_edit(&call, &mut manager, yolo_mode).await
            })
        }),
        metadata: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(old: &str, new: &str) -> EditSpec {
        EditSpec {
            old_text: old.into(),
            new_text: new.into(),
            replace_all: false,
        }
    }

    #[test]
    fn applies_edits_in_sequence() {
        let out = apply_edits("a b c", &[spec("a", "x"), spec("x b", "y")]).unwrap();
        assert_eq!(out, "y c");
    }

    #[test]
    fn fails_whole_batch_on_missing_text() {
        let err = apply_edits("a b c", &[spec("a", "x"), spec("zzz", "y")]).unwrap_err();
        assert!(err.starts_with("edit 2"));
    }

    #[test]
    fn rejects_ambiguous_without_replace_all() {
        let err = apply_edits("a a", &[spec("a", "b")]).unwrap_err();
        assert!(err.contains("2 locations"));
        let mut all = spec("a", "b");
        all.replace_all = true;
        assert_eq!(apply_edits("a a", &[all]).unwrap(), "b b");
    }

    #[test]
    fn preserves_crlf() {
        let out = apply_edits("one\r\ntwo\r\n", &[spec("one\ntwo", "1\n2")]).unwrap();
        assert_eq!(out, "1\r\n2\r\n");
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(parse_edits(&json!([])).is_err());
        assert!(parse_edits(&json!([{ "old_text": "a" }])).is_err());
        assert!(parse_edits(&json!("nope")).is_err());
        assert_eq!(
            parse_edits(&json!([{ "old_text": "a", "new_text": "b" }])).unwrap(),
            vec![spec("a", "b")]
        );
    }

    #[tokio::test]
    async fn failed_batch_leaves_file_untouched() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "alpha beta").unwrap();
        let call = ToolCall {
            id: "1".into(),
            name: "MultiEdit".into(),
            arguments: json!({
                "path": path.to_string_lossy(),
                "edits": [
                    { "old_text": "alpha", "new_text": "ALPHA" },
                    { "old_text": "missing", "new_text": "x" }
                ]
            }),
        };
        let mut mgr = FileSecurityManager::new(crate::security::FileSecurity::default());
        let result = multi_edit(&call, &mut mgr, true).await.unwrap();
        assert!(result.is_error);
        assert!(result.content.contains("no changes were made"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha beta");
    }

    #[tokio::test]
    async fn successful_batch_writes_file() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "alpha beta").unwrap();
        let call = ToolCall {
            id: "1".into(),
            name: "MultiEdit".into(),
            arguments: json!({
                "path": path.to_string_lossy(),
                "edits": [
                    { "old_text": "alpha", "new_text": "ALPHA" },
                    { "old_text": "beta", "new_text": "BETA" }
                ]
            }),
        };
        let mut mgr = FileSecurityManager::new(crate::security::FileSecurity::default());
        let result = multi_edit(&call, &mut mgr, true).await.unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ALPHA BETA");
    }
}

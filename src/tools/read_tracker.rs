//! Tracks which files the agent has read, so that edits are only applied to a
//! file whose current contents the model has actually seen.
//!
//! Every successful `Read`/`MultiRead` records a hash of the file's bytes.
//! `Edit`, `MultiEdit` and `Write` (when overwriting an existing file) are
//! refused unless the file was read in this session *and* has not changed
//! since — which stops the model from editing against a guessed or stale
//! version of a file. A successful write records the new contents, so the
//! model can make several edits in a row without re-reading.

use crate::tools::path::resolve_project_path;
use crate::tools::types::ToolCall;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Tools whose successful completion means the model has seen a file's
/// current contents.
pub const READ_TOOLS: &[&str] = &["Read", "MultiRead"];
/// Tools that modify an existing file and therefore require a prior read.
pub const EDIT_TOOLS: &[&str] = &["Edit", "MultiEdit", "Write"];

type Digest32 = [u8; 32];

#[derive(Default)]
pub struct ReadTracker {
    files: Mutex<HashMap<PathBuf, Digest32>>,
}

fn hash_bytes(bytes: &[u8]) -> Digest32 {
    Sha256::digest(bytes).into()
}

async fn hash_file(path: &Path) -> Option<Digest32> {
    tokio::fs::read(path).await.ok().map(|b| hash_bytes(&b))
}

impl ReadTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the current contents of `path` as seen by the model.
    pub async fn record(&self, path: &Path) {
        match hash_file(path).await {
            Some(digest) => {
                self.files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(path.to_path_buf(), digest);
            }
            None => self.forget(path),
        }
    }

    pub fn forget(&self, path: &Path) {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }

    /// Forget every file, e.g. when the conversation context is cleared and
    /// the model no longer has any file contents in view.
    pub fn clear(&self) {
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn has_read(&self, path: &Path) -> bool {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(path)
    }

    /// Check that `path` may be modified. Files that do not exist yet may
    /// always be written (creating a new file needs no prior read).
    /// Returns a message for the model when the edit must be refused.
    pub async fn check_can_modify(&self, tool: &str, path: &Path) -> Result<(), String> {
        if !path.is_file() {
            return Ok(());
        }
        let current = match hash_file(path).await {
            Some(digest) => digest,
            // Unreadable: let the tool itself report the real error.
            None => return Ok(()),
        };
        let seen = self
            .files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .copied();
        match seen {
            None => Err(format!(
                "{} refused: you have not read '{}' in this conversation. Read the file first so the change is based on its actual contents, then retry.",
                tool,
                path.display()
            )),
            Some(digest) if digest != current => Err(format!(
                "{} refused: '{}' has changed since you last read it (modified by a command, another tool or the user). Read it again and base the change on its current contents.",
                tool,
                path.display()
            )),
            Some(_) => Ok(()),
        }
    }
}

/// Paths a read tool call touched, resolved the same way the tools resolve them.
pub fn paths_read_by(call: &ToolCall) -> Vec<PathBuf> {
    match call.name.as_str() {
        "Read" => call
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .and_then(|p| resolve_project_path(p).ok())
            .into_iter()
            .collect(),
        "MultiRead" => call
            .arguments
            .get("paths")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter_map(|p| resolve_project_path(p).ok())
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The file an editing tool call targets.
pub fn path_modified_by(call: &ToolCall) -> Option<PathBuf> {
    if !EDIT_TOOLS.contains(&call.name.as_str()) {
        return None;
    }
    call.arguments
        .get("path")
        .and_then(|v| v.as_str())
        .and_then(|p| resolve_project_path(p).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_in_project() -> tempfile::TempDir {
        tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn new_files_can_be_written_without_read() {
        let dir = temp_in_project();
        let tracker = ReadTracker::new();
        let path = dir.path().join("new.txt");
        assert!(tracker.check_can_modify("Write", &path).await.is_ok());
    }

    #[tokio::test]
    async fn existing_file_requires_read() {
        let dir = temp_in_project();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let tracker = ReadTracker::new();

        let err = tracker.check_can_modify("Edit", &path).await.unwrap_err();
        assert!(err.contains("have not read"));

        tracker.record(&path).await;
        assert!(tracker.check_can_modify("Edit", &path).await.is_ok());
    }

    #[tokio::test]
    async fn external_change_invalidates_read() {
        let dir = temp_in_project();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let tracker = ReadTracker::new();
        tracker.record(&path).await;

        std::fs::write(&path, "two").unwrap();
        let err = tracker.check_can_modify("Edit", &path).await.unwrap_err();
        assert!(err.contains("changed since you last read"));

        tracker.record(&path).await;
        assert!(tracker.check_can_modify("Edit", &path).await.is_ok());
    }

    #[tokio::test]
    async fn clear_forgets_everything() {
        let dir = temp_in_project();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let tracker = ReadTracker::new();
        tracker.record(&path).await;
        tracker.clear();
        assert!(!tracker.has_read(&path));
    }

    #[test]
    fn extracts_paths_from_calls() {
        let call = ToolCall {
            id: "1".into(),
            name: "MultiRead".into(),
            arguments: serde_json::json!({ "paths": ["Cargo.toml", "src/lib.rs"] }),
        };
        assert_eq!(paths_read_by(&call).len(), 2);

        let call = ToolCall {
            id: "2".into(),
            name: "MultiEdit".into(),
            arguments: serde_json::json!({ "path": "Cargo.toml", "edits": [] }),
        };
        assert!(path_modified_by(&call).unwrap().ends_with("Cargo.toml"));

        let call = ToolCall {
            id: "3".into(),
            name: "Bash".into(),
            arguments: serde_json::json!({ "path": "Cargo.toml" }),
        };
        assert!(path_modified_by(&call).is_none());
    }
}

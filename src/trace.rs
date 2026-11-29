//! Time-travel tracing.
//!
//! Every request the agent sends to a model is recorded as a *step*: the exact
//! system prompt, tool definitions, message list and sampling parameters, plus
//! the response, token usage and timing. Every change a file tool makes is
//! recorded as a before/after snapshot tied to the step that caused it.
//!
//! Content is stored once in a content-addressed blob table (keyed by SHA-256),
//! so a step is just a list of hashes and a long conversation stays O(n) in
//! storage rather than O(n²).
//!
//! On top of that record this module can:
//! - reconstruct exactly what the model saw at any step,
//! - fork a conversation at a step (optionally with edited messages, an edited
//!   response, a different system prompt or model) so it can be replayed,
//! - plan and apply a restore of the working tree to the state it had before a
//!   step, detecting files that changed outside the agent's record.

use crate::anthropic::{ContentBlock, Message};
use crate::database::DatabaseManager;
use crate::tools::{Tool, ToolCall};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Row, SqlitePool};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

/// Files larger than this are recorded as "too large" and cannot be restored.
pub const MAX_SNAPSHOT_BYTES: u64 = 5 * 1024 * 1024;
/// Upper bound on files captured when a tool touches a whole directory.
pub const MAX_DIR_SNAPSHOT_FILES: usize = 2000;

/// Tools whose `path` argument names a file or directory they may change.
const FILE_MUTATING_TOOLS: &[&str] = &[
    "Write",
    "Edit",
    "MultiEdit",
    "delete_file",
    "create_directory",
];

/// Tools with side effects the trace cannot capture (shell commands, MCP).
pub fn has_untracked_side_effects(tool_name: &str) -> bool {
    tool_name == "bash" || tool_name == "Bash" || tool_name.starts_with("mcp_")
}

/// Tracing is on whenever a database is configured, unless FLEXORAMA_TRACE=0.
pub fn tracing_enabled() -> bool {
    !matches!(
        std::env::var("FLEXORAMA_TRACE").ok().as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

pub fn hash_content(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

// ---------------------------------------------------------------------------
// Message codec
// ---------------------------------------------------------------------------

/// Serialize a message faithfully. Unlike the provider wire format this keeps
/// `thought_signature` (needed to replay Gemini tool calls).
pub fn encode_message(message: &Message) -> String {
    let mut value = serde_json::to_value(message).unwrap_or(Value::Null);
    if let Some(blocks) = value.get_mut("content").and_then(|c| c.as_array_mut()) {
        for (block, original) in blocks.iter_mut().zip(&message.content) {
            if let (Some(signature), Some(obj)) =
                (&original.thought_signature, block.as_object_mut())
            {
                obj.insert(
                    "thought_signature".to_string(),
                    Value::String(signature.clone()),
                );
            }
        }
    }
    value.to_string()
}

pub fn decode_message(encoded: &str) -> Result<Message> {
    let value: Value = serde_json::from_str(encoded)?;
    let mut message: Message = serde_json::from_value(value.clone())?;
    if let Some(blocks) = value.get("content").and_then(|c| c.as_array()) {
        for (block, decoded) in blocks.iter().zip(message.content.iter_mut()) {
            if let Some(sig) = block.get("thought_signature").and_then(|s| s.as_str()) {
                decoded.thought_signature = Some(sig.to_string());
            }
        }
    }
    Ok(message)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

fn encode_tools(tools: &[Tool]) -> String {
    let defs: Vec<ToolDefinition> = tools
        .iter()
        .map(|t| ToolDefinition {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
        })
        .collect();
    serde_json::to_string(&defs).unwrap_or_else(|_| "[]".to_string())
}

/// Tool calls requested by an assistant message.
pub fn tool_calls_in(message: &Message) -> Vec<ToolCall> {
    message
        .content
        .iter()
        .filter(|b| b.block_type == "tool_use")
        .filter_map(|b| {
            Some(ToolCall {
                id: b.id.clone()?,
                name: b.name.clone()?,
                arguments: b.input.clone().unwrap_or(Value::Object(Default::default())),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct StepRecord {
    pub id: String,
    pub conversation_id: String,
    pub step_index: i64,
    pub turn_id: String,
    pub iteration: i64,
    pub created_at: DateTime<Utc>,
    pub model: String,
    pub provider: String,
    pub system_prompt_hash: Option<String>,
    pub base_system_prompt_hash: Option<String>,
    pub tools_hash: String,
    pub message_hashes: Vec<String>,
    pub max_tokens: i64,
    pub temperature: f64,
    pub effort: String,
    pub response_hash: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub duration_ms: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Absent,
    Dir,
    Text,
    Binary,
    TooLarge,
}

impl FileKind {
    fn as_str(&self) -> &'static str {
        match self {
            FileKind::Absent => "absent",
            FileKind::Dir => "dir",
            FileKind::Text => "text",
            FileKind::Binary => "binary",
            FileKind::TooLarge => "too_large",
        }
    }

    fn parse(s: &str) -> FileKind {
        match s {
            "dir" => FileKind::Dir,
            "text" => FileKind::Text,
            "binary" => FileKind::Binary,
            "too_large" => FileKind::TooLarge,
            _ => FileKind::Absent,
        }
    }
}

/// The state of one path at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct FileState {
    pub kind: FileKind,
    /// Text content, or base64 for binary files.
    pub content: Option<String>,
    pub size: u64,
}

impl FileState {
    fn absent() -> Self {
        Self {
            kind: FileKind::Absent,
            content: None,
            size: 0,
        }
    }

    fn hash(&self) -> Option<String> {
        self.content.as_deref().map(hash_content)
    }

    /// Two states are the same if kind and content match.
    fn same_as(&self, kind: FileKind, hash: Option<&str>) -> bool {
        self.kind == kind && self.hash().as_deref() == hash
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileChangeRecord {
    pub id: String,
    pub conversation_id: String,
    pub step_id: Option<String>,
    pub step_index: Option<i64>,
    pub tool_use_id: String,
    pub tool_name: String,
    pub path: String,
    pub before_kind: FileKind,
    pub before_hash: Option<String>,
    pub after_kind: FileKind,
    pub after_hash: Option<String>,
    pub seq: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForkInfo {
    pub conversation_id: String,
    pub forked_from_step: i64,
    pub forked_from_step_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Lineage {
    pub parent_conversation_id: String,
    pub forked_from_step: i64,
    pub forked_from_step_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Head {
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

pub async fn run_migrations(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS trace_blobs (
            hash TEXT PRIMARY KEY,
            content TEXT NOT NULL,
            size INTEGER NOT NULL DEFAULT 0
        )
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS trace_steps (
            id TEXT PRIMARY KEY,
            conversation_id TEXT NOT NULL,
            step_index INTEGER NOT NULL,
            turn_id TEXT NOT NULL,
            iteration INTEGER NOT NULL,
            created_at DATETIME NOT NULL,
            model TEXT NOT NULL,
            provider TEXT NOT NULL,
            system_prompt_hash TEXT,
            base_system_prompt_hash TEXT,
            tools_hash TEXT NOT NULL,
            message_hashes TEXT NOT NULL,
            max_tokens INTEGER NOT NULL DEFAULT 0,
            temperature REAL NOT NULL DEFAULT 0,
            effort TEXT NOT NULL DEFAULT '',
            response_hash TEXT,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            duration_ms INTEGER NOT NULL DEFAULT 0,
            error TEXT,
            UNIQUE (conversation_id, step_index),
            FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS trace_file_changes (
            id TEXT PRIMARY KEY,
            conversation_id TEXT NOT NULL,
            step_id TEXT,
            tool_use_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            path TEXT NOT NULL,
            before_kind TEXT NOT NULL,
            before_hash TEXT,
            after_kind TEXT NOT NULL,
            after_hash TEXT,
            seq INTEGER NOT NULL,
            created_at DATETIME NOT NULL,
            FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS conversation_heads (
            conversation_id TEXT PRIMARY KEY,
            system_prompt_hash TEXT,
            message_hashes TEXT NOT NULL,
            updated_at DATETIME NOT NULL,
            FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(pool)
    .await?;

    for column in [
        "ALTER TABLE conversations ADD COLUMN parent_conversation_id TEXT",
        "ALTER TABLE conversations ADD COLUMN forked_from_step INTEGER",
        "ALTER TABLE conversations ADD COLUMN forked_from_step_id TEXT",
    ] {
        // Ignore "duplicate column" on databases that already have it.
        sqlx::query(AssertSqlSafe(column)).execute(pool).await.ok();
    }

    for index in [
        "CREATE INDEX IF NOT EXISTS idx_trace_steps_conversation ON trace_steps(conversation_id, step_index)",
        "CREATE INDEX IF NOT EXISTS idx_trace_file_changes_conversation ON trace_file_changes(conversation_id, seq)",
        "CREATE INDEX IF NOT EXISTS idx_trace_file_changes_step ON trace_file_changes(step_id)",
        "CREATE INDEX IF NOT EXISTS idx_conversations_parent ON conversations(parent_conversation_id)",
    ] {
        sqlx::query(AssertSqlSafe(index)).execute(pool).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

fn row_to_step(row: &sqlx::sqlite::SqliteRow) -> Result<StepRecord> {
    let hashes: String = row.get("message_hashes");
    Ok(StepRecord {
        id: row.get("id"),
        conversation_id: row.get("conversation_id"),
        step_index: row.get("step_index"),
        turn_id: row.get("turn_id"),
        iteration: row.get("iteration"),
        created_at: row.get("created_at"),
        model: row.get("model"),
        provider: row.get("provider"),
        system_prompt_hash: row.get("system_prompt_hash"),
        base_system_prompt_hash: row.get("base_system_prompt_hash"),
        tools_hash: row.get("tools_hash"),
        message_hashes: serde_json::from_str(&hashes).context("corrupt message_hashes")?,
        max_tokens: row.get("max_tokens"),
        temperature: row.get("temperature"),
        effort: row.get("effort"),
        response_hash: row.get("response_hash"),
        input_tokens: row.get("input_tokens"),
        output_tokens: row.get("output_tokens"),
        duration_ms: row.get("duration_ms"),
        error: row.get("error"),
    })
}

fn row_to_file_change(row: &sqlx::sqlite::SqliteRow) -> FileChangeRecord {
    let before_kind: String = row.get("before_kind");
    let after_kind: String = row.get("after_kind");
    FileChangeRecord {
        id: row.get("id"),
        conversation_id: row.get("conversation_id"),
        step_id: row.get("step_id"),
        step_index: row.get("step_index"),
        tool_use_id: row.get("tool_use_id"),
        tool_name: row.get("tool_name"),
        path: row.get("path"),
        before_kind: FileKind::parse(&before_kind),
        before_hash: row.get("before_hash"),
        after_kind: FileKind::parse(&after_kind),
        after_hash: row.get("after_hash"),
        seq: row.get("seq"),
        created_at: row.get("created_at"),
    }
}

const STEP_COLUMNS: &str = "id, conversation_id, step_index, turn_id, iteration, created_at, model, provider, \
    system_prompt_hash, base_system_prompt_hash, tools_hash, message_hashes, max_tokens, temperature, effort, \
    response_hash, input_tokens, output_tokens, duration_ms, error";

impl DatabaseManager {
    /// Store content (idempotent) and return its hash.
    pub async fn put_blob(&self, content: &str) -> Result<String> {
        let hash = hash_content(content);
        self.put_blob_with_hash(&hash, content).await?;
        Ok(hash)
    }

    async fn put_blob_with_hash(&self, hash: &str, content: &str) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO trace_blobs (hash, content, size) VALUES (?, ?, ?)")
            .bind(hash)
            .bind(content)
            .bind(content.len() as i64)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub async fn get_blob(&self, hash: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT content FROM trace_blobs WHERE hash = ?")
            .bind(hash)
            .fetch_optional(self.pool())
            .await?;
        Ok(row.map(|r| r.get("content")))
    }

    pub async fn get_blobs(&self, hashes: &[String]) -> Result<HashMap<String, String>> {
        let unique: Vec<&String> = hashes.iter().collect::<HashSet<_>>().into_iter().collect();
        let mut out = HashMap::with_capacity(unique.len());
        for chunk in unique.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT hash, content FROM trace_blobs WHERE hash IN ({})",
                placeholders
            );
            let mut query = sqlx::query(AssertSqlSafe(sql.as_str()));
            for hash in chunk {
                query = query.bind(hash.as_str());
            }
            for row in query.fetch_all(self.pool()).await? {
                out.insert(row.get("hash"), row.get("content"));
            }
        }
        Ok(out)
    }

    async fn require_blob(&self, hash: &str) -> Result<String> {
        self.get_blob(hash)
            .await?
            .ok_or_else(|| anyhow!("trace blob {} is missing", hash))
    }

    /// Decode a list of message hashes back into messages.
    pub async fn load_messages(&self, hashes: &[String]) -> Result<Vec<Message>> {
        let blobs = self.get_blobs(hashes).await?;
        hashes
            .iter()
            .map(|h| {
                let encoded = blobs
                    .get(h)
                    .ok_or_else(|| anyhow!("trace blob {} is missing", h))?;
                decode_message(encoded)
            })
            .collect()
    }

    pub async fn trace_insert_step(&self, step: &StepRecord) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO trace_steps (id, conversation_id, step_index, turn_id, iteration, created_at, model,
                provider, system_prompt_hash, base_system_prompt_hash, tools_hash, message_hashes,
                max_tokens, temperature, effort, response_hash, input_tokens, output_tokens, duration_ms, error)
            VALUES (?, ?,
                (SELECT COALESCE(MAX(step_index) + 1, 0) FROM trace_steps WHERE conversation_id = ?),
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&step.id)
        .bind(&step.conversation_id)
        .bind(&step.conversation_id)
        .bind(&step.turn_id)
        .bind(step.iteration)
        .bind(step.created_at)
        .bind(&step.model)
        .bind(&step.provider)
        .bind(&step.system_prompt_hash)
        .bind(&step.base_system_prompt_hash)
        .bind(&step.tools_hash)
        .bind(serde_json::to_string(&step.message_hashes)?)
        .bind(step.max_tokens)
        .bind(step.temperature)
        .bind(&step.effort)
        .bind(&step.response_hash)
        .bind(step.input_tokens)
        .bind(step.output_tokens)
        .bind(step.duration_ms)
        .bind(&step.error)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn trace_complete_step(
        &self,
        step_id: &str,
        response_hash: Option<&str>,
        input_tokens: i64,
        output_tokens: i64,
        duration_ms: i64,
        error: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE trace_steps
            SET response_hash = ?, input_tokens = ?, output_tokens = ?, duration_ms = ?, error = ?
            WHERE id = ?
            "#,
        )
        .bind(response_hash)
        .bind(input_tokens)
        .bind(output_tokens)
        .bind(duration_ms)
        .bind(error)
        .bind(step_id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn trace_list_steps(&self, conversation_id: &str) -> Result<Vec<StepRecord>> {
        let sql = format!(
            "SELECT {} FROM trace_steps WHERE conversation_id = ? ORDER BY step_index ASC",
            STEP_COLUMNS
        );
        let rows = sqlx::query(AssertSqlSafe(sql.as_str()))
            .bind(conversation_id)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(row_to_step).collect()
    }

    pub async fn trace_get_step(&self, step_id: &str) -> Result<Option<StepRecord>> {
        let sql = format!("SELECT {} FROM trace_steps WHERE id = ?", STEP_COLUMNS);
        let row = sqlx::query(AssertSqlSafe(sql.as_str()))
            .bind(step_id)
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(row_to_step).transpose()
    }

    pub async fn trace_get_step_by_index(
        &self,
        conversation_id: &str,
        step_index: i64,
    ) -> Result<Option<StepRecord>> {
        let sql = format!(
            "SELECT {} FROM trace_steps WHERE conversation_id = ? AND step_index = ?",
            STEP_COLUMNS
        );
        let row = sqlx::query(AssertSqlSafe(sql.as_str()))
            .bind(conversation_id)
            .bind(step_index)
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(row_to_step).transpose()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn trace_record_file_change(
        &self,
        conversation_id: &str,
        step_id: Option<&str>,
        tool_use_id: &str,
        tool_name: &str,
        path: &str,
        before: &FileState,
        after: &FileState,
    ) -> Result<()> {
        let before_hash = match &before.content {
            Some(c) => Some(self.put_blob(c).await?),
            None => None,
        };
        let after_hash = match &after.content {
            Some(c) => Some(self.put_blob(c).await?),
            None => None,
        };
        sqlx::query(
            r#"
            INSERT INTO trace_file_changes (id, conversation_id, step_id, tool_use_id, tool_name, path,
                before_kind, before_hash, after_kind, after_hash, seq, created_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                (SELECT COALESCE(MAX(seq) + 1, 0) FROM trace_file_changes WHERE conversation_id = ?), ?)
            "#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(conversation_id)
        .bind(step_id)
        .bind(tool_use_id)
        .bind(tool_name)
        .bind(path)
        .bind(before.kind.as_str())
        .bind(before_hash)
        .bind(after.kind.as_str())
        .bind(after_hash)
        .bind(conversation_id)
        .bind(Utc::now())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// All file changes in a conversation, in order, with the step index they
    /// belong to.
    pub async fn trace_file_changes(&self, conversation_id: &str) -> Result<Vec<FileChangeRecord>> {
        let rows = sqlx::query(
            r#"
            SELECT f.id, f.conversation_id, f.step_id, s.step_index, f.tool_use_id, f.tool_name, f.path,
                f.before_kind, f.before_hash, f.after_kind, f.after_hash, f.seq, f.created_at
            FROM trace_file_changes f
            LEFT JOIN trace_steps s ON s.id = f.step_id
            WHERE f.conversation_id = ?
            ORDER BY f.seq ASC
            "#,
        )
        .bind(conversation_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_file_change).collect())
    }

    pub async fn trace_save_head(
        &self,
        conversation_id: &str,
        system_prompt_hash: Option<&str>,
        message_hashes: &[String],
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO conversation_heads (conversation_id, system_prompt_hash, message_hashes, updated_at)
            VALUES (?, ?, ?, ?)
            ON CONFLICT(conversation_id) DO UPDATE SET
                system_prompt_hash = excluded.system_prompt_hash,
                message_hashes = excluded.message_hashes,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(conversation_id)
        .bind(system_prompt_hash)
        .bind(serde_json::to_string(message_hashes)?)
        .bind(Utc::now())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The exact message list a conversation ended with, if it was recorded.
    pub async fn trace_get_head(&self, conversation_id: &str) -> Result<Option<Head>> {
        let row = sqlx::query(
            "SELECT system_prompt_hash, message_hashes FROM conversation_heads WHERE conversation_id = ?",
        )
        .bind(conversation_id)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else { return Ok(None) };
        let sp_hash: Option<String> = row.get("system_prompt_hash");
        let hashes: Vec<String> = serde_json::from_str(&row.get::<String, _>("message_hashes"))?;
        let system_prompt = match sp_hash {
            Some(h) => Some(self.require_blob(&h).await?),
            None => None,
        };
        let messages = self.load_messages(&hashes).await?;
        Ok(Some(Head {
            system_prompt,
            messages,
        }))
    }

    pub async fn set_conversation_fork(
        &self,
        conversation_id: &str,
        parent_conversation_id: &str,
        forked_from_step: i64,
        forked_from_step_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE conversations SET parent_conversation_id = ?, forked_from_step = ?, forked_from_step_id = ? WHERE id = ?",
        )
        .bind(parent_conversation_id)
        .bind(forked_from_step)
        .bind(forked_from_step_id)
        .bind(conversation_id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn conversation_lineage(&self, conversation_id: &str) -> Result<Option<Lineage>> {
        let row = sqlx::query(
            "SELECT parent_conversation_id, forked_from_step, forked_from_step_id FROM conversations WHERE id = ?",
        )
        .bind(conversation_id)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.and_then(|r| {
            let parent: Option<String> = r.get("parent_conversation_id");
            parent.map(|parent_conversation_id| Lineage {
                parent_conversation_id,
                forked_from_step: r.get::<Option<i64>, _>("forked_from_step").unwrap_or(0),
                forked_from_step_id: r.get("forked_from_step_id"),
            })
        }))
    }

    pub async fn conversation_forks(&self, conversation_id: &str) -> Result<Vec<ForkInfo>> {
        let rows = sqlx::query(
            r#"
            SELECT id, forked_from_step, forked_from_step_id, created_at
            FROM conversations WHERE parent_conversation_id = ?
            ORDER BY forked_from_step ASC, created_at ASC
            "#,
        )
        .bind(conversation_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| ForkInfo {
                conversation_id: r.get("id"),
                forked_from_step: r.get::<Option<i64>, _>("forked_from_step").unwrap_or(0),
                forked_from_step_id: r.get("forked_from_step_id"),
                created_at: r.get("created_at"),
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Recorder (used by the agent loop)
// ---------------------------------------------------------------------------

/// Writes steps, file changes and conversation heads. Keeps a cache of blob
/// hashes it has already stored so each message is written only once.
pub struct TraceRecorder {
    db: Arc<DatabaseManager>,
    known_blobs: std::sync::Mutex<HashSet<String>>,
}

pub struct StepHandle {
    pub id: String,
    started: Instant,
}

pub struct StepInput<'a> {
    pub conversation_id: &'a str,
    pub turn_id: &'a str,
    pub iteration: i64,
    pub model: &'a str,
    pub provider: &'a str,
    pub system_prompt: Option<&'a str>,
    pub base_system_prompt: Option<&'a str>,
    pub tools: &'a [Tool],
    pub messages: &'a [Message],
    pub max_tokens: u32,
    pub temperature: f32,
    pub effort: &'a str,
}

impl TraceRecorder {
    pub fn new(db: Arc<DatabaseManager>) -> Self {
        Self {
            db,
            known_blobs: std::sync::Mutex::new(HashSet::new()),
        }
    }

    pub fn database(&self) -> &Arc<DatabaseManager> {
        &self.db
    }

    async fn put(&self, content: &str) -> Result<String> {
        let hash = hash_content(content);
        let known = self
            .known_blobs
            .lock()
            .map(|k| k.contains(&hash))
            .unwrap_or(false);
        if !known {
            self.db.put_blob_with_hash(&hash, content).await?;
            if let Ok(mut k) = self.known_blobs.lock() {
                k.insert(hash.clone());
            }
        }
        Ok(hash)
    }

    async fn put_messages(&self, messages: &[Message]) -> Result<Vec<String>> {
        let mut hashes = Vec::with_capacity(messages.len());
        for message in messages {
            hashes.push(self.put(&encode_message(message)).await?);
        }
        Ok(hashes)
    }

    async fn put_optional(&self, content: Option<&str>) -> Result<Option<String>> {
        match content {
            Some(c) => Ok(Some(self.put(c).await?)),
            None => Ok(None),
        }
    }

    pub async fn begin_step(&self, input: StepInput<'_>) -> Result<StepHandle> {
        let message_hashes = self.put_messages(input.messages).await?;
        let system_prompt_hash = self.put_optional(input.system_prompt).await?;
        let base_system_prompt_hash = self.put_optional(input.base_system_prompt).await?;
        let tools_hash = self.put(&encode_tools(input.tools)).await?;
        let id = Uuid::new_v4().to_string();
        let step = StepRecord {
            id: id.clone(),
            conversation_id: input.conversation_id.to_string(),
            step_index: 0, // assigned by the database
            turn_id: input.turn_id.to_string(),
            iteration: input.iteration,
            created_at: Utc::now(),
            model: input.model.to_string(),
            provider: input.provider.to_string(),
            system_prompt_hash,
            base_system_prompt_hash,
            tools_hash,
            message_hashes,
            max_tokens: input.max_tokens as i64,
            temperature: input.temperature as f64,
            effort: input.effort.to_string(),
            response_hash: None,
            input_tokens: 0,
            output_tokens: 0,
            duration_ms: 0,
            error: None,
        };
        self.db.trace_insert_step(&step).await?;
        Ok(StepHandle {
            id,
            started: Instant::now(),
        })
    }

    pub async fn finish_step(
        &self,
        handle: &StepHandle,
        response: Result<&[ContentBlock], &str>,
        input_tokens: u32,
        output_tokens: u32,
    ) -> Result<()> {
        let duration_ms = handle.started.elapsed().as_millis() as i64;
        let (response_hash, error) = match response {
            Ok(blocks) => {
                let message = Message {
                    role: "assistant".to_string(),
                    content: blocks.to_vec(),
                };
                (Some(self.put(&encode_message(&message)).await?), None)
            }
            Err(e) => (None, Some(e)),
        };
        self.db
            .trace_complete_step(
                &handle.id,
                response_hash.as_deref(),
                input_tokens as i64,
                output_tokens as i64,
                duration_ms,
                error,
            )
            .await
    }

    pub async fn save_head(
        &self,
        conversation_id: &str,
        system_prompt: Option<&str>,
        messages: &[Message],
    ) -> Result<()> {
        let hashes = self.put_messages(messages).await?;
        let sp_hash = self.put_optional(system_prompt).await?;
        self.db
            .trace_save_head(conversation_id, sp_hash.as_deref(), &hashes)
            .await
    }

    pub async fn record_file_change(
        &self,
        conversation_id: &str,
        step_id: Option<&str>,
        call: &ToolCall,
        path: &Path,
        before: &FileState,
        after: &FileState,
    ) -> Result<()> {
        self.db
            .trace_record_file_change(
                conversation_id,
                step_id,
                &call.id,
                &call.name,
                &path.to_string_lossy(),
                before,
                after,
            )
            .await
    }
}

// ---------------------------------------------------------------------------
// File snapshots
// ---------------------------------------------------------------------------

/// Absolute paths a file tool call may change.
pub fn mutated_paths(call: &ToolCall) -> Vec<PathBuf> {
    if !FILE_MUTATING_TOOLS.contains(&call.name.as_str()) {
        return Vec::new();
    }
    call.arguments
        .get("path")
        .and_then(|p| p.as_str())
        .and_then(|p| crate::tools::path::expand_and_absolutize(p).ok())
        .into_iter()
        .collect()
}

/// Capture one path (not recursing into directories).
pub fn capture_file(path: &Path) -> FileState {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return FileState::absent(),
    };
    if meta.is_dir() {
        return FileState {
            kind: FileKind::Dir,
            content: None,
            size: 0,
        };
    }
    let size = meta.len();
    if size > MAX_SNAPSHOT_BYTES {
        return FileState {
            kind: FileKind::TooLarge,
            content: None,
            size,
        };
    }
    match std::fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => FileState {
                kind: FileKind::Text,
                content: Some(text),
                size,
            },
            Err(e) => FileState {
                kind: FileKind::Binary,
                content: Some(base64::engine::general_purpose::STANDARD.encode(e.into_bytes())),
                size,
            },
        },
        Err(_) => FileState {
            kind: FileKind::TooLarge,
            content: None,
            size,
        },
    }
}

/// Capture a path and, if it is a directory, everything under it.
pub fn capture_tree(root: &Path) -> BTreeMap<PathBuf, FileState> {
    let mut out = BTreeMap::new();
    let state = capture_file(root);
    let is_dir = state.kind == FileKind::Dir;
    out.insert(root.to_path_buf(), state);
    if is_dir {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if out.len() >= MAX_DIR_SNAPSHOT_FILES {
                    return out;
                }
                let path = entry.path();
                let state = capture_file(&path);
                if state.kind == FileKind::Dir {
                    stack.push(path.clone());
                }
                out.insert(path, state);
            }
        }
    }
    out
}

/// Pairs of (path, before, after) for paths whose state differs.
pub fn diff_trees(
    before: &BTreeMap<PathBuf, FileState>,
    after: &BTreeMap<PathBuf, FileState>,
) -> Vec<(PathBuf, FileState, FileState)> {
    let keys: std::collections::BTreeSet<&PathBuf> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter_map(|path| {
            let b = before.get(path).cloned().unwrap_or_else(FileState::absent);
            let a = after.get(path).cloned().unwrap_or_else(FileState::absent);
            (b != a).then(|| (path.clone(), b, a))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreOp {
    Write,
    Delete,
    CreateDir,
    RemoveDir,
    /// Already in the target state.
    Unchanged,
    /// Target content was not captured (too large) and cannot be restored.
    Unrestorable,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreAction {
    pub path: String,
    pub op: RestoreOp,
    pub target_kind: FileKind,
    #[serde(skip)]
    pub target_hash: Option<String>,
    /// The file on disk differs from what the agent last left there: something
    /// outside this conversation changed it, and restoring would discard that.
    pub conflict: bool,
    pub current_kind: FileKind,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreOutcome {
    pub path: String,
    pub op: RestoreOp,
    pub ok: bool,
    pub message: Option<String>,
}

/// Work out how to put every file the conversation touched at or after
/// `from_step_index` back to the state it had before that step.
pub async fn plan_restore(
    db: &DatabaseManager,
    conversation_id: &str,
    from_step_index: i64,
) -> Result<Vec<RestoreAction>> {
    let changes = db.trace_file_changes(conversation_id).await?;
    // path -> (target before-state, last recorded after-state)
    let mut per_path: BTreeMap<String, (FileKind, Option<String>, FileKind, Option<String>)> =
        BTreeMap::new();
    for change in changes
        .iter()
        .filter(|c| c.step_index.map(|i| i >= from_step_index).unwrap_or(false))
    {
        per_path
            .entry(change.path.clone())
            .and_modify(|entry| {
                entry.2 = change.after_kind;
                entry.3 = change.after_hash.clone();
            })
            .or_insert((
                change.before_kind,
                change.before_hash.clone(),
                change.after_kind,
                change.after_hash.clone(),
            ));
    }

    let mut actions = Vec::with_capacity(per_path.len());
    for (path, (target_kind, target_hash, last_kind, last_hash)) in per_path {
        let current = capture_file(Path::new(&path));
        let conflict = !(current.same_as(last_kind, last_hash.as_deref())
            || (current.kind == FileKind::TooLarge && last_kind == FileKind::TooLarge));
        let op = if current.same_as(target_kind, target_hash.as_deref()) {
            RestoreOp::Unchanged
        } else {
            match target_kind {
                FileKind::Absent if current.kind == FileKind::Dir => RestoreOp::RemoveDir,
                FileKind::Absent => RestoreOp::Delete,
                FileKind::Dir => RestoreOp::CreateDir,
                FileKind::Text | FileKind::Binary => RestoreOp::Write,
                FileKind::TooLarge => RestoreOp::Unrestorable,
            }
        };
        actions.push(RestoreAction {
            path,
            op,
            target_kind,
            target_hash,
            conflict: conflict && op != RestoreOp::Unchanged,
            current_kind: current.kind,
        });
    }
    Ok(actions)
}

/// Apply a restore plan. Refuses if any action conflicts unless `force`.
pub async fn apply_restore(
    db: &DatabaseManager,
    actions: &[RestoreAction],
    force: bool,
) -> Result<Vec<RestoreOutcome>> {
    let conflicts: Vec<&str> = actions
        .iter()
        .filter(|a| a.conflict)
        .map(|a| a.path.as_str())
        .collect();
    if !conflicts.is_empty() && !force {
        bail!(
            "{} file(s) changed outside this conversation since the agent last touched them; \
             restoring would discard those changes: {}",
            conflicts.len(),
            conflicts.join(", ")
        );
    }

    // Directories first (shallowest first), then files, then removals (deepest first).
    let depth = |p: &str| Path::new(p).components().count();
    let mut ordered: Vec<&RestoreAction> = actions.iter().collect();
    ordered.sort_by_key(|a| match a.op {
        RestoreOp::CreateDir => (0, depth(&a.path) as i64),
        RestoreOp::Write => (1, 0),
        RestoreOp::Delete => (2, -(depth(&a.path) as i64)),
        RestoreOp::RemoveDir => (3, -(depth(&a.path) as i64)),
        _ => (4, 0),
    });

    let mut outcomes = Vec::with_capacity(ordered.len());
    for action in ordered {
        let path = Path::new(&action.path);
        let result: Result<()> = match action.op {
            RestoreOp::Unchanged => Ok(()),
            RestoreOp::Unrestorable => Err(anyhow!(
                "file was larger than {} bytes when recorded; its content was not captured",
                MAX_SNAPSHOT_BYTES
            )),
            RestoreOp::CreateDir => std::fs::create_dir_all(path).map_err(Into::into),
            RestoreOp::RemoveDir => std::fs::remove_dir(path)
                .map_err(|e| anyhow!("{} (directories are only removed when empty)", e)),
            RestoreOp::Delete => match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            },
            RestoreOp::Write => {
                async {
                    let hash = action
                        .target_hash
                        .as_deref()
                        .ok_or_else(|| anyhow!("no recorded content"))?;
                    let content = db.require_blob(hash).await?;
                    let bytes = if action.target_kind == FileKind::Binary {
                        base64::engine::general_purpose::STANDARD.decode(content)?
                    } else {
                        content.into_bytes()
                    };
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(path, bytes)?;
                    Ok(())
                }
                .await
            }
        };
        outcomes.push(RestoreOutcome {
            path: action.path.clone(),
            op: action.op,
            ok: result.is_ok(),
            message: result.err().map(|e| e.to_string()),
        });
    }
    Ok(outcomes)
}

// ---------------------------------------------------------------------------
// Fork
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ForkMode {
    /// Fork with the step's input. Replay asks the model again.
    #[default]
    Request,
    /// Fork with the step's input plus its (possibly edited) response. Replay
    /// runs the response's tool calls, then continues.
    Response,
}

/// Replace a field of one content block. `message_index` indexes the forked
/// message list: the step's input, followed by its response in `Response` mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockEdit {
    pub message_index: usize,
    pub block_index: usize,
    #[serde(default)]
    pub text: Option<String>,
    /// Tool result content.
    #[serde(default)]
    pub content: Option<String>,
    /// Tool call arguments.
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub is_error: Option<bool>,
    /// Drop the block entirely.
    #[serde(default)]
    pub remove: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ForkRequest {
    #[serde(default)]
    pub mode: ForkMode,
    #[serde(default)]
    pub edits: Vec<BlockEdit>,
    /// Replaces the base system prompt (skills are still prepended at send time).
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Keep only the first N messages of the forked list (after edits).
    #[serde(default)]
    pub truncate_to: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ForkState {
    pub source_step: StepRecord,
    pub messages: Vec<Message>,
    pub system_prompt: Option<String>,
    pub model: String,
}

pub fn apply_edits(messages: &mut Vec<Message>, edits: &[BlockEdit]) -> Result<()> {
    // Apply removals last, from the back, so indices in other edits stay valid.
    let mut removals: Vec<(usize, usize)> = Vec::new();
    for edit in edits {
        let message = messages.get_mut(edit.message_index).ok_or_else(|| {
            anyhow!(
                "edit refers to message {} which does not exist",
                edit.message_index
            )
        })?;
        let block = message.content.get_mut(edit.block_index).ok_or_else(|| {
            anyhow!(
                "edit refers to block {} of message {} which does not exist",
                edit.block_index,
                edit.message_index
            )
        })?;
        if edit.remove {
            removals.push((edit.message_index, edit.block_index));
            continue;
        }
        if let Some(text) = &edit.text {
            if block.block_type != "text" && block.block_type != "thinking" {
                bail!(
                    "block {}/{} is '{}', not text",
                    edit.message_index,
                    edit.block_index,
                    block.block_type
                );
            }
            block.text = Some(text.clone());
        }
        if let Some(content) = &edit.content {
            if block.block_type != "tool_result" {
                bail!(
                    "block {}/{} is '{}', not a tool result",
                    edit.message_index,
                    edit.block_index,
                    block.block_type
                );
            }
            block.content = Some(content.clone());
        }
        if let Some(is_error) = edit.is_error {
            block.is_error = Some(is_error);
        }
        if let Some(input) = &edit.input {
            if block.block_type != "tool_use" {
                bail!(
                    "block {}/{} is '{}', not a tool call",
                    edit.message_index,
                    edit.block_index,
                    block.block_type
                );
            }
            block.input = Some(input.clone());
        }
    }
    removals.sort_unstable_by(|a, b| b.cmp(a));
    removals.dedup();
    for (m, b) in removals {
        messages[m].content.remove(b);
    }
    messages.retain(|m| !m.content.is_empty());
    Ok(())
}

/// Reconstruct the state to fork from, applying the request's edits.
pub async fn build_fork_state(
    db: &DatabaseManager,
    step_id: &str,
    request: &ForkRequest,
) -> Result<ForkState> {
    let step = db
        .trace_get_step(step_id)
        .await?
        .ok_or_else(|| anyhow!("step {} not found", step_id))?;
    let mut messages = db.load_messages(&step.message_hashes).await?;
    if request.mode == ForkMode::Response {
        let hash = step.response_hash.as_deref().ok_or_else(|| {
            anyhow!(
                "step {} has no recorded response (it failed or was cancelled)",
                step.step_index
            )
        })?;
        messages.push(decode_message(&db.require_blob(hash).await?)?);
    }
    apply_edits(&mut messages, &request.edits)?;
    if let Some(n) = request.truncate_to {
        messages.truncate(n);
    }
    if messages.is_empty() {
        bail!("the forked conversation would be empty");
    }

    let system_prompt = match &request.system_prompt {
        Some(p) => Some(p.clone()),
        None => match step
            .base_system_prompt_hash
            .as_deref()
            .or(step.system_prompt_hash.as_deref())
        {
            Some(h) => Some(db.require_blob(h).await?),
            None => None,
        },
    };
    let model = request.model.clone().unwrap_or_else(|| step.model.clone());
    Ok(ForkState {
        source_step: step,
        messages,
        system_prompt,
        model,
    })
}

/// Persist a fork as a new conversation and return its id.
pub async fn create_fork_conversation(
    db: &DatabaseManager,
    state: &ForkState,
    subagent: Option<&str>,
) -> Result<String> {
    let conversation_id = db
        .create_conversation(state.system_prompt.clone(), &state.model, subagent)
        .await?;
    db.set_conversation_fork(
        &conversation_id,
        &state.source_step.conversation_id,
        state.source_step.step_index,
        &state.source_step.id,
    )
    .await?;

    let mut hashes = Vec::with_capacity(state.messages.len());
    for message in &state.messages {
        hashes.push(db.put_blob(&encode_message(message)).await?);
    }
    let sp_hash = match &state.system_prompt {
        Some(p) => Some(db.put_blob(p).await?),
        None => None,
    };
    db.trace_save_head(&conversation_id, sp_hash.as_deref(), &hashes)
        .await?;

    // Mirror the readable text into the flat message table so the fork shows
    // up (with previews) wherever conversations are listed.
    for message in &state.messages {
        let text: Vec<&str> = message
            .content
            .iter()
            .filter(|b| b.block_type == "text")
            .filter_map(|b| b.text.as_deref())
            .collect();
        if !text.is_empty() {
            db.add_message(
                &conversation_id,
                &message.role,
                &text.join("\n"),
                &state.model,
                0,
            )
            .await?;
        }
    }
    Ok(conversation_id)
}

/// What a conversation can do when replayed from its current head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayStart {
    /// Ends with a user message or tool results: ask the model.
    AskModel,
    /// Ends with an assistant message with tool calls: run them first.
    RunPendingTools,
    /// Ends with a final assistant reply: nothing to replay.
    Nothing,
}

pub fn replay_start(messages: &[Message]) -> ReplayStart {
    match messages.last() {
        None => ReplayStart::Nothing,
        Some(m) if m.role == "user" => ReplayStart::AskModel,
        Some(m) if !tool_calls_in(m).is_empty() => ReplayStart::RunPendingTools,
        Some(_) => ReplayStart::Nothing,
    }
}

/// Unified diff between two text states (for display).
pub fn text_diff(path: &str, before: Option<&str>, after: Option<&str>) -> String {
    let before = before.unwrap_or("");
    let after = after.unwrap_or("");
    similar::TextDiff::from_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{}", path), &format!("b/{}", path))
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn test_db() -> (Arc<DatabaseManager>, TempDir) {
        let dir = TempDir::new().unwrap();
        let db = DatabaseManager::new(dir.path().join("trace.db"))
            .await
            .unwrap();
        (Arc::new(db), dir)
    }

    fn user(text: &str) -> Message {
        Message {
            role: "user".into(),
            content: vec![ContentBlock::text(text.into())],
        }
    }

    fn assistant_tool(id: &str, name: &str, input: Value) -> Message {
        Message {
            role: "assistant".into(),
            content: vec![
                ContentBlock::text("calling a tool".into()),
                ContentBlock::tool_use(id.into(), name.into(), input),
            ],
        }
    }

    #[test]
    fn message_codec_preserves_thought_signature() {
        let mut block = ContentBlock::tool_use(
            "t1".into(),
            "glob".into(),
            serde_json::json!({"pattern": "*"}),
        );
        block.thought_signature = Some("sig-123".into());
        let message = Message {
            role: "assistant".into(),
            content: vec![block],
        };
        let decoded = decode_message(&encode_message(&message)).unwrap();
        assert_eq!(
            decoded.content[0].thought_signature.as_deref(),
            Some("sig-123")
        );
        assert_eq!(decoded.content[0].name.as_deref(), Some("glob"));
    }

    #[tokio::test]
    async fn steps_round_trip_and_get_sequential_indices() {
        let (db, _dir) = test_db().await;
        let conv = db.create_conversation(None, "m", None).await.unwrap();
        let recorder = TraceRecorder::new(db.clone());
        let messages = vec![user("hello")];
        for i in 0..3 {
            let handle = recorder
                .begin_step(StepInput {
                    conversation_id: &conv,
                    turn_id: "turn",
                    iteration: i,
                    model: "m",
                    provider: "anthropic",
                    system_prompt: Some("sys"),
                    base_system_prompt: Some("sys"),
                    tools: &[],
                    messages: &messages,
                    max_tokens: 100,
                    temperature: 0.5,
                    effort: "medium",
                })
                .await
                .unwrap();
            let response = vec![ContentBlock::text(format!("reply {}", i))];
            recorder
                .finish_step(&handle, Ok(&response), 10, 5)
                .await
                .unwrap();
        }
        let steps = db.trace_list_steps(&conv).await.unwrap();
        assert_eq!(
            steps.iter().map(|s| s.step_index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(steps[2].output_tokens, 5);
        let loaded = db.load_messages(&steps[0].message_hashes).await.unwrap();
        assert_eq!(loaded[0].content[0].text.as_deref(), Some("hello"));
        let response = decode_message(
            &db.get_blob(steps[1].response_hash.as_ref().unwrap())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(response.content[0].text.as_deref(), Some("reply 1"));
    }

    #[tokio::test]
    async fn head_round_trips() {
        let (db, _dir) = test_db().await;
        let conv = db.create_conversation(None, "m", None).await.unwrap();
        let recorder = TraceRecorder::new(db.clone());
        let messages = vec![
            user("a"),
            assistant_tool("t1", "glob", serde_json::json!({})),
        ];
        recorder
            .save_head(&conv, Some("prompt"), &messages)
            .await
            .unwrap();
        let head = db.trace_get_head(&conv).await.unwrap().unwrap();
        assert_eq!(head.system_prompt.as_deref(), Some("prompt"));
        assert_eq!(head.messages.len(), 2);
        assert_eq!(replay_start(&head.messages), ReplayStart::RunPendingTools);
    }

    #[test]
    fn apply_edits_changes_and_removes_blocks() {
        let mut messages = vec![
            user("original"),
            assistant_tool("t1", "glob", serde_json::json!({"pattern": "*.rs"})),
        ];
        apply_edits(
            &mut messages,
            &[
                BlockEdit {
                    message_index: 0,
                    block_index: 0,
                    text: Some("edited".into()),
                    content: None,
                    input: None,
                    is_error: None,
                    remove: false,
                },
                BlockEdit {
                    message_index: 1,
                    block_index: 1,
                    text: None,
                    content: None,
                    input: Some(serde_json::json!({"pattern": "*.md"})),
                    is_error: None,
                    remove: false,
                },
                BlockEdit {
                    message_index: 1,
                    block_index: 0,
                    text: None,
                    content: None,
                    input: None,
                    is_error: None,
                    remove: true,
                },
            ],
        )
        .unwrap();
        assert_eq!(messages[0].content[0].text.as_deref(), Some("edited"));
        assert_eq!(messages[1].content.len(), 1);
        assert_eq!(
            messages[1].content[0].input.as_ref().unwrap()["pattern"],
            "*.md"
        );
    }

    #[test]
    fn apply_edits_rejects_wrong_block_type() {
        let mut messages = vec![user("x")];
        let err = apply_edits(
            &mut messages,
            &[BlockEdit {
                message_index: 0,
                block_index: 0,
                text: None,
                content: Some("r".into()),
                input: None,
                is_error: None,
                remove: false,
            }],
        );
        assert!(err.is_err());
    }

    #[test]
    fn capture_and_diff_trees_detect_changes() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("d");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "one").unwrap();
        let before = capture_tree(&root);
        std::fs::write(root.join("a.txt"), "two").unwrap();
        std::fs::write(root.join("b.bin"), [0xff, 0x00, 0xfe]).unwrap();
        let after = capture_tree(&root);
        let changes = diff_trees(&before, &after);
        assert_eq!(changes.len(), 2);
        let bin = changes.iter().find(|c| c.0.ends_with("b.bin")).unwrap();
        assert_eq!(bin.1.kind, FileKind::Absent);
        assert_eq!(bin.2.kind, FileKind::Binary);
    }

    async fn record_step(db: &Arc<DatabaseManager>, conv: &str) -> String {
        let recorder = TraceRecorder::new(db.clone());
        let handle = recorder
            .begin_step(StepInput {
                conversation_id: conv,
                turn_id: "t",
                iteration: 1,
                model: "m",
                provider: "p",
                system_prompt: None,
                base_system_prompt: None,
                tools: &[],
                messages: &[user("x")],
                max_tokens: 1,
                temperature: 0.0,
                effort: "",
            })
            .await
            .unwrap();
        handle.id
    }

    #[tokio::test]
    async fn restore_puts_files_back_and_detects_conflicts() {
        let (db, _dir) = test_db().await;
        let work = TempDir::new().unwrap();
        let conv = db.create_conversation(None, "m", None).await.unwrap();
        let recorder = TraceRecorder::new(db.clone());
        let call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: Value::Null,
        };

        let edited = work.path().join("edited.txt");
        let created = work.path().join("created.txt");
        std::fs::write(&edited, "v1").unwrap();

        // Step 0: edit edited.txt v1 -> v2
        let s0 = record_step(&db, &conv).await;
        let before = capture_file(&edited);
        std::fs::write(&edited, "v2").unwrap();
        recorder
            .record_file_change(
                &conv,
                Some(&s0),
                &call("a", "Edit"),
                &edited,
                &before,
                &capture_file(&edited),
            )
            .await
            .unwrap();

        // Step 1: create created.txt, edit edited.txt v2 -> v3
        let s1 = record_step(&db, &conv).await;
        let before = capture_file(&created);
        std::fs::write(&created, "new").unwrap();
        recorder
            .record_file_change(
                &conv,
                Some(&s1),
                &call("b", "Write"),
                &created,
                &before,
                &capture_file(&created),
            )
            .await
            .unwrap();
        let before = capture_file(&edited);
        std::fs::write(&edited, "v3").unwrap();
        recorder
            .record_file_change(
                &conv,
                Some(&s1),
                &call("c", "Edit"),
                &edited,
                &before,
                &capture_file(&edited),
            )
            .await
            .unwrap();

        // Restoring to before step 1: created.txt goes, edited.txt back to v2.
        let plan = plan_restore(&db, &conv, 1).await.unwrap();
        assert_eq!(plan.len(), 2);
        assert!(plan.iter().all(|a| !a.conflict));
        let outcomes = apply_restore(&db, &plan, false).await.unwrap();
        assert!(outcomes.iter().all(|o| o.ok), "{:?}", outcomes);
        assert!(!created.exists());
        assert_eq!(std::fs::read_to_string(&edited).unwrap(), "v2");

        // Someone edits the file by hand; restoring to step 0 now conflicts.
        std::fs::write(&edited, "hand edit").unwrap();
        let plan = plan_restore(&db, &conv, 0).await.unwrap();
        let edited_action = plan
            .iter()
            .find(|a| a.path.ends_with("edited.txt"))
            .unwrap();
        assert!(edited_action.conflict);
        assert!(apply_restore(&db, &plan, false).await.is_err());
        apply_restore(&db, &plan, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(&edited).unwrap(), "v1");
    }

    #[tokio::test]
    async fn fork_builds_conversation_with_edits_and_lineage() {
        let (db, _dir) = test_db().await;
        let conv = db
            .create_conversation(Some("base".into()), "m", None)
            .await
            .unwrap();
        let recorder = TraceRecorder::new(db.clone());
        let input = vec![user("do it")];
        let handle = recorder
            .begin_step(StepInput {
                conversation_id: &conv,
                turn_id: "t",
                iteration: 1,
                model: "m",
                provider: "p",
                system_prompt: Some("skills\n\nbase"),
                base_system_prompt: Some("base"),
                tools: &[],
                messages: &input,
                max_tokens: 1,
                temperature: 0.0,
                effort: "",
            })
            .await
            .unwrap();
        let response = assistant_tool("t1", "glob", serde_json::json!({"pattern": "*"}));
        recorder
            .finish_step(&handle, Ok(&response.content), 1, 1)
            .await
            .unwrap();

        let request = ForkRequest {
            mode: ForkMode::Response,
            edits: vec![BlockEdit {
                message_index: 1,
                block_index: 1,
                text: None,
                content: None,
                input: Some(serde_json::json!({"pattern": "*.rs"})),
                is_error: None,
                remove: false,
            }],
            system_prompt: None,
            model: Some("other".into()),
            truncate_to: None,
        };
        let state = build_fork_state(&db, &handle.id, &request).await.unwrap();
        assert_eq!(state.system_prompt.as_deref(), Some("base"));
        assert_eq!(state.model, "other");
        assert_eq!(replay_start(&state.messages), ReplayStart::RunPendingTools);

        let fork = create_fork_conversation(&db, &state, None).await.unwrap();
        let lineage = db.conversation_lineage(&fork).await.unwrap().unwrap();
        assert_eq!(lineage.parent_conversation_id, conv);
        assert_eq!(lineage.forked_from_step, 0);
        assert_eq!(db.conversation_forks(&conv).await.unwrap().len(), 1);
        let head = db.trace_get_head(&fork).await.unwrap().unwrap();
        assert_eq!(
            head.messages[1].content[1].input.as_ref().unwrap()["pattern"],
            "*.rs"
        );
    }
}

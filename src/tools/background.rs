//! Background shell commands: start a command with `Bash` and
//! `run_in_background: true`, then poll its output with `BashOutput` and stop
//! it with `KillShell`. Meant for dev servers, watchers and long test runs that
//! would otherwise block the conversation or hit the foreground timeout.
//!
//! Output (stdout and stderr interleaved) is kept in a bounded buffer per
//! shell. Each `BashOutput` call returns only what arrived since the previous
//! call. Shells live for the whole process; when the runtime shuts down, the
//! wait task is dropped and its guard kills the command's process group.

use crate::tools::bash::{build_command, ProcessGroupGuard};
use crate::tools::types::{Tool, ToolCall, ToolResult};
use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::oneshot;

/// Output retained per shell; older output is discarded first.
const MAX_BUFFER_BYTES: usize = 2 * 1024 * 1024;
/// Most output returned by a single BashOutput call (the tail is kept).
const MAX_READ_BYTES: usize = 30_000;
/// How many background shells may run at once.
const MAX_RUNNING: usize = 16;
/// Upper bound for BashOutput's wait_ms.
const MAX_WAIT_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq)]
pub enum ShellStatus {
    Running,
    Exited(Option<i32>),
    Killed,
    Failed(String),
}

impl ShellStatus {
    fn describe(&self) -> String {
        match self {
            ShellStatus::Running => "running".to_string(),
            ShellStatus::Exited(Some(code)) => format!("exited with code {}", code),
            ShellStatus::Exited(None) => "exited (terminated by signal)".to_string(),
            ShellStatus::Killed => "killed".to_string(),
            ShellStatus::Failed(e) => format!("failed: {}", e),
        }
    }
}

struct ShellState {
    buffer: Vec<u8>,
    /// Bytes discarded from the front of `buffer` so far.
    dropped: usize,
    /// Absolute offset up to which output has been returned to the model.
    read_pos: usize,
    status: ShellStatus,
    finished_at: Option<Instant>,
}

struct Shell {
    id: String,
    command: String,
    pid: Option<u32>,
    started: Instant,
    state: Mutex<ShellState>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl Shell {
    fn lock(&self) -> std::sync::MutexGuard<'_, ShellState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn append(&self, bytes: &[u8]) {
        let mut st = self.lock();
        st.buffer.extend_from_slice(bytes);
        if st.buffer.len() > MAX_BUFFER_BYTES {
            let excess = st.buffer.len() - MAX_BUFFER_BYTES;
            st.buffer.drain(..excess);
            st.dropped += excess;
        }
    }

    fn total_written(&self) -> usize {
        let st = self.lock();
        st.dropped + st.buffer.len()
    }

    fn status(&self) -> ShellStatus {
        self.lock().status.clone()
    }

    fn set_status(&self, status: ShellStatus) {
        let mut st = self.lock();
        if st.status == ShellStatus::Running {
            st.status = status;
            st.finished_at = Some(Instant::now());
        }
    }

    /// Take all output not yet returned, plus notes about anything lost.
    fn take_new_output(&self) -> String {
        let mut st = self.lock();
        let total = st.dropped + st.buffer.len();
        let mut notes = String::new();
        let mut start = st.read_pos.max(st.dropped);
        if st.read_pos < st.dropped {
            notes.push_str(&format!(
                "[{} bytes of output were discarded before they could be read]\n",
                st.dropped - st.read_pos
            ));
        }
        if total - start > MAX_READ_BYTES {
            let skipped = total - start - MAX_READ_BYTES;
            notes.push_str(&format!(
                "[{} bytes of new output skipped; showing the last {} bytes]\n",
                skipped, MAX_READ_BYTES
            ));
            start = total - MAX_READ_BYTES;
        }
        let slice = &st.buffer[start - st.dropped..];
        let text = String::from_utf8_lossy(slice).into_owned();
        st.read_pos = total;
        format!("{}{}", notes, text)
    }

    fn elapsed(&self) -> Duration {
        let st = self.lock();
        st.finished_at.unwrap_or_else(Instant::now) - self.started
    }

    fn summary_line(&self) -> String {
        format!(
            "{}: {} ({}s) — {}",
            self.id,
            self.status().describe(),
            self.elapsed().as_secs(),
            self.command
        )
    }
}

static SHELLS: LazyLock<Mutex<HashMap<String, Arc<Shell>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn shells() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Shell>>> {
    SHELLS.lock().unwrap_or_else(|e| e.into_inner())
}

fn get_shell(id: &str) -> Option<Arc<Shell>> {
    shells().get(id).cloned()
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(mut reader: R, shell: Arc<Shell>) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => shell.append(&buf[..n]),
            }
        }
    });
}

/// Start `command` in the background and return its shell id.
/// The caller is responsible for permission checks.
pub fn spawn_background(command: &str) -> Result<String, String> {
    let running = shells()
        .values()
        .filter(|s| s.status() == ShellStatus::Running)
        .count();
    if running >= MAX_RUNNING {
        return Err(format!(
            "Too many background shells running ({}). Stop one with KillShell first.",
            running
        ));
    }

    let mut child = build_command(command)
        .spawn()
        .map_err(|e| format!("Error starting background command: {}", e))?;
    let pid = child.id();
    let id = format!("bash_{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let (kill_tx, kill_rx) = oneshot::channel::<()>();

    let shell = Arc::new(Shell {
        id: id.clone(),
        command: command.to_string(),
        pid,
        started: Instant::now(),
        state: Mutex::new(ShellState {
            buffer: Vec::new(),
            dropped: 0,
            read_pos: 0,
            status: ShellStatus::Running,
            finished_at: None,
        }),
        kill_tx: Mutex::new(Some(kill_tx)),
    });

    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, shell.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, shell.clone());
    }

    let waiter = shell.clone();
    tokio::spawn(async move {
        // Dropping the guard (on kill, or if this task is dropped at runtime
        // shutdown) kills the whole process group.
        let mut guard = ProcessGroupGuard { pid };
        tokio::select! {
            status = child.wait() => {
                guard.disarm();
                match status {
                    Ok(s) => waiter.set_status(ShellStatus::Exited(s.code())),
                    Err(e) => waiter.set_status(ShellStatus::Failed(e.to_string())),
                }
            }
            _ = kill_rx => {
                drop(guard);
                let _ = child.kill().await;
                waiter.set_status(ShellStatus::Killed);
            }
        }
    });

    shells().insert(id.clone(), shell);
    Ok(id)
}

/// Stop a background shell. Returns its final status.
pub async fn kill_shell(id: &str) -> Result<ShellStatus, String> {
    let shell = get_shell(id).ok_or_else(|| unknown_shell(id))?;
    if shell.status() != ShellStatus::Running {
        return Ok(shell.status());
    }
    if let Some(tx) = shell
        .kill_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = tx.send(());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while shell.status() == ShellStatus::Running && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(shell.status())
}

/// Kill every running background shell (e.g. on shutdown).
pub async fn kill_all() {
    let ids: Vec<String> = shells().keys().cloned().collect();
    for id in ids {
        let _ = kill_shell(&id).await;
    }
}

fn unknown_shell(id: &str) -> String {
    let known: Vec<String> = shells().keys().cloned().collect();
    if known.is_empty() {
        format!(
            "No background shell with id '{}'. No background shells have been started.",
            id
        )
    } else {
        format!(
            "No background shell with id '{}'. Known shells: {}",
            id,
            known.join(", ")
        )
    }
}

fn list_shells() -> String {
    let mut all: Vec<Arc<Shell>> = shells().values().cloned().collect();
    if all.is_empty() {
        return "No background shells have been started.".to_string();
    }
    all.sort_by_key(|s| s.started);
    let mut out = String::from("Background shells:\n");
    for s in all {
        out.push_str(&s.summary_line());
        out.push('\n');
    }
    out
}

/// Read new output from a background shell, optionally waiting up to
/// `wait` for new output or for the command to finish.
pub async fn read_output(id: &str, wait: Duration) -> Result<String, String> {
    let shell = get_shell(id).ok_or_else(|| unknown_shell(id))?;

    let deadline = Instant::now() + wait;
    let seen = shell.lock().read_pos;
    while Instant::now() < deadline
        && shell.status() == ShellStatus::Running
        && shell.total_written() == seen
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Give the reader tasks a moment to drain pipes after the process exits.
    if shell.status() != ShellStatus::Running {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let status = shell.status();
    let output = shell.take_new_output();
    let mut header = format!(
        "Shell {}: {} ({}s elapsed{})\nCommand: {}\n",
        shell.id,
        status.describe(),
        shell.elapsed().as_secs(),
        shell
            .pid
            .map(|p| format!(", pid {}", p))
            .unwrap_or_default(),
        shell.command
    );
    if output.is_empty() {
        header.push_str("(no new output)");
    } else {
        header.push_str("--- new output ---\n");
        header.push_str(&output);
    }
    Ok(header)
}

fn result(call: &ToolCall, outcome: Result<String, String>) -> ToolResult {
    match outcome {
        Ok(content) => ToolResult {
            tool_use_id: call.id.clone(),
            content,
            is_error: false,
        },
        Err(content) => ToolResult {
            tool_use_id: call.id.clone(),
            content,
            is_error: true,
        },
    }
}

pub async fn bash_output(call: &ToolCall) -> Result<ToolResult> {
    let id = call.arguments.get("shell_id").and_then(|v| v.as_str());
    let wait_ms = call
        .arguments
        .get("wait_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(MAX_WAIT_MS);
    let outcome = match id {
        Some(id) if !id.is_empty() => read_output(id, Duration::from_millis(wait_ms)).await,
        _ => Ok(list_shells()),
    };
    Ok(result(call, outcome))
}

pub async fn kill_shell_tool(call: &ToolCall) -> Result<ToolResult> {
    let id = extract_string_arg!(call, "shell_id");
    let outcome = kill_shell(id)
        .await
        .map(|status| format!("Shell {}: {}", id, status.describe()));
    Ok(result(call, outcome))
}

pub fn bash_output_sync(
    call: ToolCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult>> + Send>> {
    Box::pin(async move { bash_output(&call).await })
}

pub fn kill_shell_sync(
    call: ToolCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult>> + Send>> {
    Box::pin(async move { kill_shell_tool(&call).await })
}

pub fn create_bash_output_tool() -> Tool {
    Tool {
        name: "BashOutput".to_string(),
        description: "Read output from a command started with Bash run_in_background. Returns only output produced since the last read, plus whether the command is still running. Omit shell_id to list all background shells.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "shell_id": {
                    "type": "string",
                    "description": "Id returned by Bash when run_in_background was true (e.g. bash_1). Omit to list all background shells."
                },
                "wait_ms": {
                    "type": "integer",
                    "description": "Wait up to this many milliseconds for new output or for the command to exit before returning (default 0, max 60000)"
                }
            },
            "required": []
        }),
        handler: Box::new(bash_output_sync),
        metadata: None,
    }
}

pub fn create_kill_shell_tool() -> Tool {
    Tool {
        name: "KillShell".to_string(),
        description:
            "Stop a command started with Bash run_in_background, killing its whole process tree."
                .to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "shell_id": {
                    "type": "string",
                    "description": "Id of the background shell to stop"
                }
            },
            "required": ["shell_id"]
        }),
        handler: Box::new(kill_shell_sync),
        metadata: None,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_command_output_is_read_incrementally() {
        let id = spawn_background("echo ONE_$((1+0)); sleep 0.3; echo TWO_$((2+0))").unwrap();

        let out = read_output(&id, Duration::from_secs(5)).await.unwrap();
        assert!(out.contains("ONE_1"), "{}", out);

        // Wait until it exits; the second read only has the new line.
        let mut out = String::new();
        for _ in 0..50 {
            out.push_str(&read_output(&id, Duration::from_millis(200)).await.unwrap());
            if out.contains("exited with code 0") {
                break;
            }
        }
        assert!(out.contains("TWO_2"), "{}", out);
        assert!(!out.contains("ONE_1"), "{}", out);
        assert!(out.contains("exited with code 0"), "{}", out);

        let again = read_output(&id, Duration::ZERO).await.unwrap();
        assert!(again.contains("(no new output)"));
    }

    #[tokio::test]
    async fn kill_stops_process_tree() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let id = spawn_background(&format!("sleep 1 && touch {}", marker.display())).unwrap();

        let status = kill_shell(&id).await.unwrap();
        assert_eq!(status, ShellStatus::Killed);

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "child process survived KillShell");
    }

    #[tokio::test]
    async fn unknown_shell_is_an_error() {
        assert!(read_output("bash_does_not_exist", Duration::ZERO)
            .await
            .is_err());
        assert!(kill_shell("bash_does_not_exist").await.is_err());
    }

    #[tokio::test]
    async fn stderr_is_captured() {
        let id = spawn_background("echo oops 1>&2; exit 3").unwrap();
        let mut out = String::new();
        for _ in 0..50 {
            out.push_str(&read_output(&id, Duration::from_millis(200)).await.unwrap());
            if out.contains("exited") {
                break;
            }
        }
        assert!(out.contains("oops"), "{}", out);
        assert!(out.contains("exited with code 3"), "{}", out);
    }

    #[test]
    fn buffer_discards_oldest_and_reports_it() {
        let shell = Shell {
            id: "t".into(),
            command: "t".into(),
            pid: None,
            started: Instant::now(),
            state: Mutex::new(ShellState {
                buffer: Vec::new(),
                dropped: 0,
                read_pos: 0,
                status: ShellStatus::Running,
                finished_at: None,
            }),
            kill_tx: Mutex::new(None),
        };
        shell.append(&vec![b'a'; MAX_BUFFER_BYTES]);
        shell.append(b"tail");
        let out = shell.take_new_output();
        assert!(out.contains("discarded"));
        assert!(out.ends_with("tail"));
        assert!(shell.take_new_output().is_empty());
    }
}

use crate::security::BashSecurityManager;
use crate::tools::types::{Tool, ToolCall, ToolResult};
use anyhow::Result;
use log::{debug, info};
use serde_json::json;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Default time a command may run before it is killed.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Upper bound on a caller-supplied timeout.
pub const MAX_TIMEOUT_MS: u64 = 600_000;

fn resolve_timeout(call: &ToolCall) -> Duration {
    let ms = call
        .arguments
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .min(MAX_TIMEOUT_MS);
    Duration::from_millis(ms)
}

/// Kills the command's whole process group when dropped, so that children
/// spawned by the shell (dev servers, test runners) do not outlive a timeout
/// or a cancelled conversation.
pub(crate) struct ProcessGroupGuard {
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) pid: Option<u32>,
}

impl ProcessGroupGuard {
    pub(crate) fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid.take() {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", pid)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

pub(crate) fn build_command(command: &str) -> Command {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        cmd
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", command]);
        cmd
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // Put the shell in its own process group so the whole tree can be killed.
    #[cfg(unix)]
    cmd.process_group(0);

    cmd
}

enum RunOutcome {
    Finished(std::process::Output),
    TimedOut,
}

async fn run_command(command: &str, timeout: Duration) -> std::io::Result<RunOutcome> {
    let child = build_command(command).spawn()?;
    let mut guard = ProcessGroupGuard { pid: child.id() };

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            // The shell exited normally; leave any intentionally backgrounded
            // processes alone.
            guard.disarm();
            Ok(RunOutcome::Finished(output))
        }
        Ok(Err(e)) => Err(e),
        // Dropping the guard (and the child future) kills the process group.
        Err(_) => Ok(RunOutcome::TimedOut),
    }
}

// Convert Unix command separators to Windows PowerShell equivalents
// This function properly handles quoted strings, escape sequences, and complex command structures
fn convert_unix_separators_to_windows(command: &str) -> String {
    let mut result = String::new();
    let chars = command.chars().collect::<Vec<_>>();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let c = chars[i];

        match c {
            // Handle quoted strings - preserve them exactly as they are
            '\'' => {
                result.push(c);
                i += 1;
                // Find the closing single quote
                while i < len {
                    result.push(chars[i]);
                    if chars[i] == '\'' && (i == 0 || chars[i - 1] != '\\') {
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                result.push(c);
                i += 1;
                // Find the closing double quote
                while i < len {
                    result.push(chars[i]);
                    if chars[i] == '"' && (i == 0 || chars[i - 1] != '\\') {
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            // Handle && (logical AND) - replace with ; for PowerShell
            '&' if i + 1 < len && chars[i + 1] == '&' => {
                result.push(';');
                i += 2;
            }
            // Handle || (logical OR) - replace with ; for PowerShell (PowerShell handles this differently)
            '|' if i + 1 < len && chars[i + 1] == '|' => {
                result.push(';');
                i += 2;
            }
            // Handle ; (command separator) - keep as ; for PowerShell
            ';' => {
                result.push(';');
                i += 1;
            }
            // Handle && at end of string
            '&' if i == len - 1 => {
                result.push(';');
                i += 1;
            }
            // Handle all other characters
            _ => {
                result.push(c);
                i += 1;
            }
        }
    }

    result.trim().to_string()
}

pub async fn bash(
    call: &ToolCall,
    security_manager: &mut BashSecurityManager,
    yolo_mode: bool,
) -> Result<ToolResult> {
    let command = extract_string_arg!(call, "command").to_string();

    debug!("TOOL CALL: bash('{}')", command);

    let tool_use_id = call.id.clone();
    let mut permissions_updated = false;

    // Check security permissions
    if yolo_mode {
        debug!("YOLO MODE: Bypassing security for command '{}'", command);
    } else {
        match security_manager.check_command_permission(&command) {
            crate::security::PermissionResult::Allowed => {
                debug!("Command '{}' is allowed by security policy", command);
            }
            crate::security::PermissionResult::Denied => {
                return Ok(ToolResult {
                    tool_use_id,
                    content: format!("🔒 Security: Command '{}' is not allowed by security policy. Use /permissions to manage allowed commands.", command),
                    is_error: true,
                });
            }
            crate::security::PermissionResult::RequiresPermission => {
                // Ask user for permission
                match security_manager.ask_permission(&command).await {
                    Ok(Some(true)) => {
                        // User granted permission and wants to add to allowlist
                        info!(
                            "User granted permission for command: {} (added to allowlist)",
                            command
                        );
                        permissions_updated = true;
                    }
                    Ok(Some(false)) => {
                        // User granted permission for this time only
                        info!("User granted one-time permission for command: {}", command);
                    }
                    Ok(None) => {
                        return Ok(ToolResult {
                            tool_use_id,
                            content: format!(
                                "🔒 Security: Permission denied for command '{}'",
                                command
                            ),
                            is_error: true,
                        });
                    }
                    Err(e) => {
                        return Ok(ToolResult {
                            tool_use_id,
                            content: format!(
                                "🔒 Security: Error checking permission for command '{}': {}",
                                command, e
                            ),
                            is_error: true,
                        });
                    }
                }
            }
        }
    }

    // Convert command separators for Windows compatibility
    let processed_command = if cfg!(target_os = "windows") {
        // Convert Unix-style separators to PowerShell-compatible syntax
        convert_unix_separators_to_windows(&command)
    } else {
        command.clone()
    };

    let run_in_background = call
        .arguments
        .get("run_in_background")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if run_in_background {
        return Ok(
            match crate::tools::background::spawn_background(&processed_command) {
                Ok(shell_id) => {
                    let mut content = format!(
                        "Started background shell {} for: {}\nUse BashOutput with shell_id \"{}\" to read its output (wait_ms to wait for more), and KillShell to stop it.",
                        shell_id, command, shell_id
                    );
                    if permissions_updated {
                        content.push_str("\n\n💾 Note: This command has been added to your allowlist and saved to config.");
                    }
                    ToolResult {
                        tool_use_id,
                        content,
                        is_error: false,
                    }
                }
                Err(e) => ToolResult {
                    tool_use_id,
                    content: e,
                    is_error: true,
                },
            },
        );
    }

    let timeout = resolve_timeout(call);
    match run_command(&processed_command, timeout).await {
        Ok(RunOutcome::TimedOut) => Ok(ToolResult {
            tool_use_id,
            content: format!(
                "Command timed out after {} ms and was killed: {}\nIf it is expected to run longer, retry with a larger timeout_ms (max {} ms).",
                timeout.as_millis(),
                command,
                MAX_TIMEOUT_MS
            ),
            is_error: true,
        }),
        Ok(RunOutcome::Finished(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);

            let content = if !stderr.is_empty() {
                format!(
                    "Exit code: {}\nStdout:\n{}\nStderr:\n{}",
                    output.status.code().unwrap_or(-1),
                    stdout,
                    stderr
                )
            } else {
                format!(
                    "Exit code: {}\nOutput:\n{}",
                    output.status.code().unwrap_or(-1),
                    stdout
                )
            };

            let mut final_content = content;

            // Add a note if permissions were updated
            if permissions_updated {
                final_content.push_str("\n\n💾 Note: This command has been added to your allowlist and saved to config.");
            }

            Ok(ToolResult {
                tool_use_id,
                content: final_content,
                is_error: !output.status.success(),
            })
        }
        Err(e) => Ok(ToolResult {
            tool_use_id,
            content: format!("Error executing command '{}': {}", command, e),
            is_error: true,
        }),
    }
}

pub fn bash_sync(
    _call: ToolCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult>> + Send>> {
    Box::pin(async move {
        // For sync wrapper, we need to create a temporary bash security manager
        // This should only be used during tool recreation, the actual execution
        // should be handled by the Agent with proper security managers
        let mut bash_security_manager =
            crate::security::BashSecurityManager::new(crate::security::BashSecurity::default());
        bash(&_call, &mut bash_security_manager, false).await
    })
}

pub fn bash_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "description": "Shell command to execute. Stdin is closed, so interactive commands will not wait for input."
            },
            "timeout_ms": {
                "type": "integer",
                "description": "Kill the command if it runs longer than this many milliseconds (default 120000, max 600000). Ignored with run_in_background."
            },
            "run_in_background": {
                "type": "boolean",
                "description": "Start the command in the background and return a shell id immediately instead of waiting. Use for dev servers, watchers and long test runs; read output with BashOutput and stop with KillShell."
            }
        },
        "required": ["command"]
    })
}

pub fn create_bash_tool(
    security_manager: std::sync::Arc<tokio::sync::RwLock<BashSecurityManager>>,
    yolo_mode: bool,
) -> Tool {
    Tool {
        name: "Bash".to_string(),
        description: if yolo_mode {
            "Execute shell commands and return the output (YOLO MODE - no security checks)"
                .to_string()
        } else {
            "Execute shell commands and return the output (with security)".to_string()
        },
        input_schema: bash_schema(),
        handler: Box::new(move |call: ToolCall| {
            let security_manager = security_manager.clone();
            let yolo_mode = yolo_mode;
            Box::pin(async move {
                // Create a wrapper function that handles the mutable reference
                async fn bash_wrapper(
                    call: ToolCall,
                    security_manager: std::sync::Arc<tokio::sync::RwLock<BashSecurityManager>>,
                    yolo_mode: bool,
                ) -> Result<ToolResult> {
                    let mut manager = security_manager.write().await;
                    bash(&call, &mut *manager, yolo_mode).await
                }

                bash_wrapper(call, security_manager, yolo_mode).await
            })
        }),
        metadata: None, // TODO: Add metadata for bash tool
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_call(command: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "test-id".to_string(),
            name: "Bash".to_string(),
            arguments: command,
        }
    }

    #[test]
    fn convert_unix_separators_preserves_quoted_segments() {
        let input = "echo 'a && b' && echo c || echo d; echo \"x || y\"";
        let converted = convert_unix_separators_to_windows(input);
        assert_eq!(
            converted,
            "echo 'a && b' ; echo c ; echo d; echo \"x || y\""
        );
    }

    #[tokio::test]
    async fn bash_returns_output_for_successful_command() {
        let call = make_call(json!({ "command": "echo hello" }));
        let mut security_manager =
            BashSecurityManager::new(crate::security::BashSecurity::default());
        let result = bash(&call, &mut security_manager, true)
            .await
            .expect("bash tool call");

        assert!(!result.is_error);
        assert!(result.content.contains("Exit code: 0"));
        assert!(result.content.contains("hello"));
    }

    #[tokio::test]
    async fn bash_rejects_missing_command_argument() {
        let call = make_call(json!({}));
        let mut security_manager =
            BashSecurityManager::new(crate::security::BashSecurity::default());
        let result = bash(&call, &mut security_manager, true).await;

        assert!(result.is_err());
        let error = result.expect_err("expected missing command error");
        assert!(error.to_string().contains("Missing 'command' argument"));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn bash_kills_command_after_timeout() {
        let call = make_call(json!({ "command": "sleep 30", "timeout_ms": 200 }));
        let mut security_manager =
            BashSecurityManager::new(crate::security::BashSecurity::default());
        let started = std::time::Instant::now();
        let result = bash(&call, &mut security_manager, true)
            .await
            .expect("bash tool call");

        assert!(result.is_error);
        assert!(result.content.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_does_not_wait_for_stdin() {
        let call = make_call(json!({ "command": "cat", "timeout_ms": 5000 }));
        let mut security_manager =
            BashSecurityManager::new(crate::security::BashSecurity::default());
        let result = bash(&call, &mut security_manager, true)
            .await
            .expect("bash tool call");

        assert!(!result.is_error);
        assert!(result.content.contains("Exit code: 0"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_bash_future_kills_child_processes() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let command = format!("sleep 1 && touch {}", marker.display());
        let call = make_call(json!({ "command": command }));
        let mut security_manager =
            BashSecurityManager::new(crate::security::BashSecurity::default());

        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            bash(&call, &mut security_manager, true),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "child process survived cancellation");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_run_in_background_returns_shell_id() {
        let call = make_call(json!({ "command": "sleep 5", "run_in_background": true }));
        let mut security_manager =
            BashSecurityManager::new(crate::security::BashSecurity::default());
        let started = std::time::Instant::now();
        let result = bash(&call, &mut security_manager, true)
            .await
            .expect("bash tool call");
        assert!(!result.is_error, "{}", result.content);
        assert!(started.elapsed() < Duration::from_secs(2));
        let id = result
            .content
            .split_whitespace()
            .find(|w| w.starts_with("bash_"))
            .expect("shell id")
            .to_string();
        let status = crate::tools::background::kill_shell(&id).await.unwrap();
        assert_eq!(status, crate::tools::background::ShellStatus::Killed);
    }

    #[test]
    fn resolve_timeout_defaults_and_clamps() {
        assert_eq!(
            resolve_timeout(&make_call(json!({ "command": "x" }))),
            Duration::from_millis(DEFAULT_TIMEOUT_MS)
        );
        assert_eq!(
            resolve_timeout(&make_call(
                json!({ "command": "x", "timeout_ms": 999_999_999 })
            )),
            Duration::from_millis(MAX_TIMEOUT_MS)
        );
        assert_eq!(
            resolve_timeout(&make_call(json!({ "command": "x", "timeout_ms": 1500 }))),
            Duration::from_millis(1500)
        );
    }
}

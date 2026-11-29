use anyhow::{anyhow, Result};
use chrono::{Local, Utc};
use colored::*;
use crossterm::terminal;
use dialoguer::Select;
use indicatif::{ProgressBar, ProgressStyle};
use log::{debug, warn};
use serde_json;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::fs as async_fs;

use crate::agent::Agent;
use crate::custom_commands;
use crate::database::{Conversation as StoredConversation, Message as StoredMessage};
use crate::formatter;
use crate::help::{
    print_agent_help, print_file_permissions_help, print_help, print_hooks_help, print_mcp_help,
    print_permissions_help, print_skill_help,
};
use crate::hooks::{HookEvent, HookManager};
use crate::mcp::McpManager;
use crate::processing::create_streaming_renderer;
use crate::subagent;
use crate::tools;
use crate::tui;

/// Export the current conversation to a Markdown file and open it in the default editor
pub async fn handle_export_command(agent: &mut Agent) -> Result<()> {
    let db = agent.database_manager().ok_or_else(|| {
        anyhow!("Database is not configured. Cannot export conversation without database.")
    })?;

    let conversation_id = agent
        .current_conversation_id()
        .ok_or_else(|| anyhow!("No active conversation to export. Start a conversation first."))?
        .to_string();

    // Get conversation metadata
    let conversation = db
        .get_conversation(&conversation_id)
        .await?
        .ok_or_else(|| anyhow!("Conversation not found in database"))?;

    // Get messages and tool calls
    let messages = db.get_conversation_messages(&conversation_id).await?;
    let tool_calls = db.get_conversation_tool_calls(&conversation_id).await?;

    // Create timeline for proper ordering
    #[derive(Debug, Clone)]
    enum TimelineEntry {
        Message(StoredMessage),
        ToolCall(crate::database::ToolCallRecord),
        ToolResult(crate::database::ToolCallRecord),
    }

    let mut timeline: Vec<(chrono::DateTime<chrono::Utc>, i32, TimelineEntry)> = Vec::new();

    for message in &messages {
        timeline.push((
            message.created_at,
            0,
            TimelineEntry::Message(message.clone()),
        ));
    }

    for tool_call in &tool_calls {
        timeline.push((
            tool_call.created_at,
            1,
            TimelineEntry::ToolCall(tool_call.clone()),
        ));
        if tool_call.result_content.is_some() {
            timeline.push((
                tool_call.created_at + chrono::Duration::milliseconds(1),
                2,
                TimelineEntry::ToolResult(tool_call.clone()),
            ));
        }
    }

    timeline.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    // Build markdown content
    let mut markdown = String::new();

    // Header with metadata
    markdown.push_str("# Conversation Export\n\n");
    markdown.push_str(&format!("**Exported:** {}\\n", Utc::now().to_rfc3339()));
    markdown.push_str(&format!(
        "**Created:** {}\\n",
        conversation.created_at.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S")
    ));
    markdown.push_str(&format!(
        "**Updated:** {}\\n",
        conversation.updated_at.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S")
    ));
    markdown.push_str(&format!("**Model:** {}\\n", conversation.model));
    if let Some(ref subagent) = conversation.subagent {
        markdown.push_str(&format!("**Subagent:** {}\\n", subagent));
    }
    markdown.push_str(&format!("**ID:** `{}`\\n", conversation.id));
    markdown.push_str("\\n---\\n\\n");

    // System prompt if exists
    if let Some(ref system_prompt) = conversation.system_prompt {
        markdown.push_str("## System Prompt\\n\\n");
        markdown.push_str(&format!("{}\\n\\n", system_prompt));
        markdown.push_str("---\\n\\n");
    }

    // Process timeline
    for (_ts, _order, entry) in timeline {
        match entry {
            TimelineEntry::Message(msg) => {
                let role_header = match msg.role.as_str() {
                    "user" => "👤 User",
                    "assistant" => "🤖 Assistant",
                    _ => &msg.role,
                };
                markdown.push_str(&format!("### {}\\n\\n", role_header));
                markdown.push_str(&msg.content);
                markdown.push_str("\\n\\n");
            }
            TimelineEntry::ToolCall(tc) => {
                markdown.push_str(&format!("#### 🔧 Tool: {}\\n\\n", tc.tool_name));
                // Try to format the JSON nicely
                match serde_json::from_str::<serde_json::Value>(&tc.tool_arguments) {
                    Ok(json) => {
                        markdown.push_str("```json\\n");
                        markdown.push_str(&serde_json::to_string_pretty(&json).unwrap_or_else(|_| tc.tool_arguments.clone()));
                        markdown.push_str("\\n```\\n\\n");
                    }
                    Err(_) => {
                        markdown.push_str(&format!("```\\n{}\\n```\\n\\n", tc.tool_arguments));
                    }
                }
            }
            TimelineEntry::ToolResult(tc) => {
                let result_header = if tc.is_error { "❌ Error" } else { "✅ Result" };
                markdown.push_str(&format!("#### {}\\n\\n", result_header));
                if let Some(ref content) = tc.result_content {
                    markdown.push_str("```\\n");
                    // Escape backticks in content to avoid breaking markdown
                    let escaped = content.replace('`', "\\`");
                    markdown.push_str(&escaped);
                    markdown.push_str("\\n```\\n\\n");
                }
            }
        }
    }

    // Create export directory if it doesn't exist
    let export_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".flexorama")
        .join("exports");

    async_fs::create_dir_all(&export_dir).await?;

    // Generate filename with timestamp
    let timestamp = Local::now().format("%Y%m%d_%H%M%S");
    let filename = format!("conversation_{}.md", timestamp);
    let file_path = export_dir.join(&filename);

    // Write the markdown file
    async_fs::write(&file_path, markdown).await?;

    app_println!(
        "{} Exported conversation to: {}",
        "✓".green(),
        file_path.display().to_string().cyan()
    );

    // Open in default editor
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| {
        #[cfg(target_os = "windows")]
        {
            "notepad".to_string()
        }
        #[cfg(not(target_os = "windows"))]
        {
            "vi".to_string()
        }
    });

    app_println!(
        "{} Opening in editor: {}",
        "→".blue(),
        editor.cyan()
    );

    let editor_result = tokio::process::Command::new(&editor)
        .arg(&file_path)
        .spawn();

    match editor_result {
        Ok(_child) => {
            app_println!(
                "{} File opened in {}",
                "✓".green(),
                editor
            );
        }
        Err(e) => {
            app_eprintln!(
                "{} Failed to open editor {}: {}",
                "✗".red(),
                editor,
                e
            );
            app_println!(
                "{} Try setting the EDITOR environment variable",
                "💡".yellow()
            );
        }
    }

    Ok(())
}

pub async fn handle_agent_command(
    args: &[&str],
    agent: &mut Agent,
    _formatter: &formatter::CodeFormatter,
    _stream: bool,
) -> Result<()> {
    let mut subagent_manager = subagent::SubagentManager::new()?;
    subagent_manager.load_all_subagents().await?;

    if args.is_empty() {
        // Show current subagent status
        if agent.is_subagent_mode() {
            app_println!("{}", "🤖 Current Subagent".cyan().bold());
            app_println!("  You are currently in a subagent session");
            app_println!("  Use '/agent exit' to return to default mode");
        } else {
            app_println!("{}", "🤖 Subagent Management".cyan().bold());
            app_println!("  No subagent currently active");
        }
        app_println!();
        print_agent_help();
        return Ok(());
    }

    match args[0] {
        "list" => {
            let subagents = subagent_manager.list_subagents();
            if subagents.is_empty() {
                app_println!(
                    "{}",
                    "No subagents configured. Use '/agent create' to create one.".yellow()
                );
                return Ok(());
            }

            app_println!("{}", "🤖 Available Subagents".cyan().bold());
            app_println!();
            for subagent in subagents {
                let status = if agent.is_subagent_mode()
                    && agent
                        .get_system_prompt()
                        .map_or(false, |p| p.contains(&subagent.system_prompt))
                {
                    "✅ Active".green().to_string()
                } else {
                    "⏸️ Inactive".yellow().to_string()
                };

                app_println!(
                    "  {} {} ({})",
                    "Agent:".bold(),
                    subagent.name.cyan(),
                    status
                );
                if !subagent.allowed_tools.is_empty() {
                    let allowed_tools: Vec<&str> =
                        subagent.allowed_tools.iter().map(|s| s.as_str()).collect();
                    app_println!("  Allowed tools: {}", allowed_tools.join(", "));
                }
                if !subagent.denied_tools.is_empty() {
                    let denied_tools: Vec<&str> =
                        subagent.denied_tools.iter().map(|s| s.as_str()).collect();
                    app_println!("  Denied tools: {}", denied_tools.join(", "));
                }
                app_println!();
            }
        }
        "create" => {
            if args.len() < 3 {
                app_println!(
                    "{} Usage: /agent create <name> <system_prompt>",
                    "⚠️".yellow()
                );
                app_println!(
                    "{} Example: /agent create rust-expert \"You are a Rust expert...\"",
                    "💡".blue()
                );
                return Ok(());
            }

            let name = args[1];
            let system_prompt = args[2..].join(" ");

            // Default tool set for new subagent - use readonly tools from metadata
            let registry = agent.tool_registry.read().await;
            let allowed_tools: Vec<String> = registry
                .get_all_tools()
                .filter(|metadata| metadata.readonly)
                .map(|metadata| metadata.name.clone())
                .collect();

            match subagent_manager
                .create_subagent(name, &system_prompt, allowed_tools, vec![])
                .await
            {
                Ok(_config) => {
                    app_println!("{} Created subagent: {}", "✅".green(), name.cyan());
                    app_println!("  Config file: ~/.flexorama/agents/{}.md", name);
                }
                Err(e) => {
                    app_eprintln!("{} Failed to create subagent: {}", "✗".red(), e);
                }
            }
        }
        "use" | "switch" => {
            if args.len() < 2 {
                app_println!("{} Usage: /agent use <name>", "⚠️".yellow());
                return Ok(());
            }

            let name = args[1];
            if let Some(config) = subagent_manager.get_subagent(name) {
                match agent.switch_to_subagent(config).await {
                    Ok(_) => {
                        // Clear conversation context when switching to subagent
                        match agent.clear_conversation_keep_agents_md().await {
                            Ok(_) => {
                                app_println!(
                                    "{} Switched to subagent: {}",
                                    "✅".green(),
                                    name.cyan()
                                );
                                app_println!("{} Conversation context cleared", "🗑️".blue());
                            }
                            Err(e) => {
                                app_println!(
                                    "{} Switched to subagent: {}",
                                    "✅".green(),
                                    name.cyan()
                                );
                                app_eprintln!(
                                    "{} Failed to clear conversation context: {}",
                                    "⚠️".yellow(),
                                    e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        app_eprintln!("{} Failed to switch to subagent: {}", "✗".red(), e);
                    }
                }
            } else {
                app_eprintln!("{} Subagent '{}' not found", "✗".red(), name);
                app_println!(
                    "{} Available subagents: {}",
                    "💡".blue(),
                    subagent_manager
                        .list_subagents()
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        "exit" => match agent.exit_subagent().await {
            Ok(_) => {
                app_println!("{} Exited subagent mode", "✅".green());
                app_println!("{} Previous conversation context restored", "🔄".blue());
            }
            Err(e) => {
                app_eprintln!("{} Failed to exit subagent mode: {}", "✗".red(), e);
            }
        },
        "delete" => {
            if args.len() < 2 {
                app_println!("{} Usage: /agent delete <name>", "⚠️".yellow());
                return Ok(());
            }

            let name = args[1];
            app_println!(
                "{} Are you sure you want to delete subagent '{}'?",
                "⚠️".yellow(),
                name
            );
            app_println!("  This action cannot be undone.");
            app_println!("  Use '/agent delete {} --confirm' to proceed", name);

            if args.len() > 2 && args[2] == "--confirm" {
                match subagent_manager.delete_subagent(name).await {
                    Ok(_) => {
                        app_println!("{} Deleted subagent: {}", "✅".green(), name);
                    }
                    Err(e) => {
                        app_eprintln!("{} Failed to delete subagent: {}", "✗".red(), e);
                    }
                }
            }
        }
        "edit" => {
            if args.len() < 2 {
                app_println!("{} Usage: /agent edit <name>", "⚠️".yellow());
                return Ok(());
            }

            let name = args[1];
            let file_path = dirs::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".flexorama")
                .join("agents")
                .join(format!("{}.md", name));

            if file_path.exists() {
                app_println!(
                    "{} Opening subagent config for editing: {}",
                    "📝".blue(),
                    file_path.display()
                );

                // Try to open in default editor
                #[cfg(target_os = "windows")]
                let _ = std::process::Command::new("notepad")
                    .arg(&file_path)
                    .status();

                #[cfg(not(target_os = "windows"))]
                {
                    if let Ok(editor) = std::env::var("EDITOR") {
                        let _ = std::process::Command::new(editor).arg(&file_path).status();
                    } else {
                        let _ = std::process::Command::new("nano").arg(&file_path).status();
                    }
                }

                app_println!(
                    "{} After editing, use '/agent reload {}' to apply changes",
                    "💡".blue(),
                    name
                );
            } else {
                app_eprintln!("{} Subagent '{}' not found", "✗".red(), name);
            }
        }
        "reload" => {
            subagent_manager.load_all_subagents().await?;
            app_println!("{} Reloaded subagent configurations", "✅".green());
        }
        "help" => {
            print_agent_help();
        }
        _ => {
            app_println!("{} Unknown agent command: {}", "⚠️".yellow(), args[0]);
            print_agent_help();
        }
    }

    Ok(())
}

pub async fn handle_shell_command(command: &str, _agent: &mut Agent) -> Result<()> {
    // Extract the shell command by removing the '!' prefix
    let shell_command = command.trim_start_matches('!').trim();

    if shell_command.is_empty() {
        app_println!(
            "{} Usage: !<command> - Execute a shell command",
            "⚠️".yellow()
        );
        app_println!("{} Examples: !dir, !ls -la, !git status", "💡".blue());
        return Ok(());
    }

    app_println!("{} Executing: {}", "🔧".blue(), shell_command);

    // Create a tool call for the Bash command
    let tool_call = tools::ToolCall {
        id: "shell_command".to_string(),
        name: "Bash".to_string(),
        arguments: serde_json::json!({
            "command": shell_command
        }),
    };

    // Execute the bash command directly without permission checks
    // This bypasses the security manager for ! commands
    execute_bash_command_directly(&tool_call)
        .await
        .map(|result| {
            if result.is_error {
                app_println!("{} Command failed:", "❌".red());
                app_println!("{}", result.content.red());
            } else {
                app_println!("{}", result.content);
            }
        })
        .map_err(|e| {
            app_eprintln!("{} Error executing shell command: {}", "✗".red(), e);
            e
        })?;

    Ok(())
}

/// Execute a bash command directly without security checks (for ! commands)
async fn execute_bash_command_directly(tool_call: &tools::ToolCall) -> Result<tools::ToolResult> {
    let command = tool_call
        .arguments
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'command' argument"))?
        .to_string();

    debug!("Direct shell command execution: {}", command);

    let tool_use_id = tool_call.id.clone();

    // Execute the command using tokio::task to spawn blocking operation
    let command_clone = command.clone();
    match tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("cmd")
                .args(["/C", &command_clone])
                .output()
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::process::Command::new("bash")
                .args(["-c", &command_clone])
                .output()
        }
    })
    .await
    {
        Ok(Ok(output)) => {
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

            Ok(tools::ToolResult {
                tool_use_id,
                content,
                is_error: !output.status.success(),
            })
        }
        Ok(Err(e)) => Ok(tools::ToolResult {
            tool_use_id,
            content: format!("Error executing command '{}': {}", command, e),
            is_error: true,
        }),
        Err(e) => Ok(tools::ToolResult {
            tool_use_id,
            content: format!("Task join error: {}", e),
            is_error: true,
        }),
    }
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    let truncated: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        format!("{}...", truncated)
    } else {
        truncated
    }
}

fn build_message_preview(messages: &[StoredMessage]) -> String {
    if messages.is_empty() {
        return "(no messages)".to_string();
    }

    // Use the first message only; keep it single line and short
    let first_message = messages
        .iter()
        .find(|m| !m.content.trim().is_empty())
        .unwrap_or(&messages[0]);

    let first_line = first_message.content.lines().next().unwrap_or("").trim();
    let single_line = first_line.split_whitespace().collect::<Vec<_>>().join(" ");

    truncate_line(&single_line, 50)
}

fn format_resume_option(conversation: &StoredConversation, preview: &str) -> String {
    let updated_local = conversation
        .updated_at
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string();

    // Single line: date + preview
    format!("{} · {}", updated_local, preview)
}

async fn build_conversation_previews(
    agent: &Agent,
    conversations: &[StoredConversation],
) -> Result<Vec<(StoredConversation, String)>> {
    let database_manager = agent
        .database_manager()
        .ok_or_else(|| anyhow!("Database is not configured"))?;

    let mut conversations_with_previews: Vec<(StoredConversation, String)> = Vec::new();

    for conversation in conversations {
        let messages = database_manager
            .get_conversation_messages(&conversation.id)
            .await?;
        if messages.is_empty() {
            continue; // Skip conversations with no messages
        }
        let preview = build_message_preview(&messages);
        conversations_with_previews.push((conversation.clone(), preview));
    }

    Ok(conversations_with_previews)
}

async fn select_conversation_index(
    prompt: &str,
    options: Vec<String>,
    cancel_message: &str,
    tui: Option<&tui::Tui>,
) -> Option<usize> {
    if let Some(tui) = tui {
        return select_index_with_tui(tui, prompt, &options, cancel_message);
    }

    let options_clone = options.clone();
    let prompt_text = prompt.to_string();
    let selection = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::task::spawn_blocking(move || {
            Select::new()
                .with_prompt(prompt_text)
                .items(&options_clone)
                .default(0) // Set first option as default
                .interact_opt()
        }),
    )
    .await;

    match selection {
        Ok(Ok(Ok(Some(index)))) => Some(index),
        Ok(Ok(Ok(None))) => {
            app_println!("{}", cancel_message.yellow());
            None
        }
        Ok(Ok(Err(e))) => {
            app_eprintln!("{} Failed to select conversation: {}", "?".red(), e);
            None
        }
        Ok(Err(e)) => {
            app_eprintln!("{} Failed to read selection: {}", "?".red(), e);
            None
        }
        Err(_) => {
            app_eprintln!(
                "{} Conversation selection timed out after 30 seconds.",
                "?".red()
            );
            None
        }
    }
}

fn select_index_with_tui(
    tui: &tui::Tui,
    prompt: &str,
    options: &[String],
    cancel_message: &str,
) -> Option<usize> {
    let selection_prompt = tui::SelectionPrompt {
        title: prompt.to_string(),
        options: options.to_vec(),
    };

    match tui.select_option(&selection_prompt) {
        Some(index) => Some(index),
        None => {
            app_println!("{}", cancel_message.yellow());
            None
        }
    }
}

pub async fn handle_resume_command(agent: &mut Agent, tui: Option<&tui::Tui>) -> Result<()> {
    if agent.database_manager().is_none() {
        app_println!(
            "{} Database is not configured; cannot resume conversations.",
            "💡".yellow()
        );
        return Ok(());
    }

    let current_id = agent.current_conversation_id();

    // Calculate how many conversations to show based on terminal height
    // Each conversation takes 1 line, reserve ~8 lines for UI chrome (title, footer, etc.)
    let max_conversations = if let Some(tui) = tui {
        if let Some(height) = tui.terminal_height() {
            (height as usize).saturating_sub(8).max(5).min(100)
        } else {
            30 // Default if we can't get terminal height
        }
    } else {
        // Non-TUI mode: use crossterm to get terminal size
        if let Ok((_, height)) = terminal::size() {
            (height as usize).saturating_sub(8).max(5).min(100)
        } else {
            30 // Default
        }
    };

    // Fetch extra in case the current conversation is among the most recent
    let fetch_count = (max_conversations + 5) as i64;
    let recent = agent.list_recent_conversations(fetch_count, None).await?;
    let available: Vec<StoredConversation> = recent
        .into_iter()
        .filter(|conv| Some(conv.id.as_str()) != current_id.as_deref())
        .take(max_conversations)
        .collect();

    if available.is_empty() {
        app_println!(
            "{} No other recent conversations found to resume.",
            "💡".yellow()
        );
        return Ok(());
    }

    let conversations_with_previews = build_conversation_previews(agent, &available).await?;

    if conversations_with_previews.is_empty() {
        app_println!(
            "{} No recent conversations with messages found to resume.",
            "💡".yellow()
        );
        return Ok(());
    }

    let options: Vec<String> = conversations_with_previews
        .iter()
        .map(|(conversation, preview)| format_resume_option(conversation, preview))
        .collect();

    let selected_index = select_conversation_index(
        "Select a conversation to resume",
        options,
        "Resume cancelled.",
        tui,
    )
    .await;

    if let Some(index) = selected_index {
        if let Some((conversation, _)) = conversations_with_previews.get(index) {
            agent.resume_conversation(&conversation.id).await?;
            app_println!(
                "{} Resumed conversation {} ({} messages loaded).",
                "✓".green(),
                conversation.id,
                agent.conversation_len()
            );
        }
    }

    Ok(())
}

pub async fn handle_search_command(
    agent: &mut Agent,
    query: &str,
    tui: Option<&tui::Tui>,
) -> Result<()> {
    if agent.database_manager().is_none() {
        app_println!(
            "{} Database is not configured; cannot search conversations.",
            "💡".yellow()
        );
        return Ok(());
    }

    let search_term = query.trim();
    if search_term.is_empty() {
        app_println!("{} Usage: /search <text>", "💡".yellow());
        return Ok(());
    }

    let current_id = agent.current_conversation_id();
    let recent = agent
        .list_recent_conversations(30, Some(search_term))
        .await?;
    let available: Vec<StoredConversation> = recent
        .into_iter()
        .filter(|conv| Some(conv.id.as_str()) != current_id.as_deref())
        .collect();

    if available.is_empty() {
        app_println!(
            "{} No conversations matched '{}'.",
            "💡".yellow(),
            search_term
        );
        return Ok(());
    }

    let conversations_with_previews = build_conversation_previews(agent, &available).await?;

    if conversations_with_previews.is_empty() {
        app_println!(
            "{} No matching conversations with messages found.",
            "💡".yellow()
        );
        return Ok(());
    }

    let options: Vec<String> = conversations_with_previews
        .iter()
        .map(|(conversation, preview)| format_resume_option(conversation, preview))
        .collect();

    let prompt = format!("Select a conversation matching \"{}\"", search_term);
    let selected_index =
        select_conversation_index(&prompt, options, "Search cancelled.", tui).await;

    if let Some(index) = selected_index {
        if let Some((conversation, _)) = conversations_with_previews.get(index) {
            agent.resume_conversation(&conversation.id).await?;
            app_println!(
                "{} Resumed conversation {} ({} messages loaded).",
                "✓".green(),
                conversation.id,
                agent.conversation_len()
            );
        }
    }

    Ok(())
}

fn print_untrusted_project_hooks_notice() {
    if let Some(path) = crate::hooks::project_hooks_path().filter(|p| p.is_file()) {
        let status = crate::hooks::project_hooks_trust_status(&path);
        if status != crate::hooks::ProjectHooksTrust::Trusted {
            app_println!(
                "{} Project hooks at {} are {} and will not run. Review them, then use '/hooks trust'.",
                "⚠️".yellow(),
                path.display(),
                if status == crate::hooks::ProjectHooksTrust::Changed {
                    "modified since you trusted them"
                } else {
                    "not trusted"
                }
            );
            app_println!();
        }
    }
}

pub fn handle_hooks_command(args: &[&str]) -> Result<()> {
    if args.is_empty() || args[0] == "list" {
        // List all configured hooks
        match HookManager::load() {
            Ok(Some(manager)) => {
                let hooks = manager.list_hooks();
                if hooks.is_empty() {
                    app_println!("{}", "No hooks configured.".yellow());
                    app_println!();
                    app_println!("Configure hooks in .flexorama/hooks.json");
                } else {
                    app_println!("{}", "🪝 Configured Hooks".cyan().bold());
                    app_println!();

                    let mut current_event = String::new();
                    for hook in hooks {
                        if hook.event != current_event {
                            if !current_event.is_empty() {
                                app_println!();
                            }
                            app_println!("  {} {}", "Event:".green().bold(), hook.event.cyan());
                            current_event = hook.event.clone();
                        }

                        let cmd_display = if hook.args.is_empty() {
                            hook.command.clone()
                        } else {
                            format!("{} {}", hook.command, hook.args.join(" "))
                        };

                        app_println!("    • {}", cmd_display);
                        if let Some(ref matcher) = hook.matcher {
                            app_println!("      Matcher: {}", matcher.cyan());
                        }
                        app_println!("      Source: {}", hook.source.dimmed());
                        if hook.continue_on_error {
                            app_println!("      {}", "continueOnError: true".dimmed());
                        }
                        if let Some(timeout) = hook.timeout_ms {
                            app_println!("      {}", format!("timeoutMs: {}ms", timeout).dimmed());
                        }
                    }
                }
                app_println!();
                print_untrusted_project_hooks_notice();
            }
            Ok(None) => {
                print_untrusted_project_hooks_notice();
                app_println!("{}", "No hooks configured.".yellow());
                app_println!();
                app_println!("Configure hooks in .flexorama/hooks.json");
            }
            Err(e) => {
                app_eprintln!("{} Failed to load hooks: {}", "✗".red(), e);
            }
        }
        return Ok(());
    }

    match args[0] {
        "path" | "paths" => {
            app_println!("{}", "🪝 Hook Configuration Paths".cyan().bold());
            app_println!();

            let paths = HookManager::get_config_paths();
            for (label, path, exists) in paths {
                let status = if exists {
                    "✓".green().to_string()
                } else {
                    "–".dimmed().to_string()
                };
                app_println!("  {} {} {}", status, label, path.display().to_string().dimmed());
            }
            app_println!();
            app_println!(
                "{}",
                "Legend: ✓ = exists, – = not found".dimmed()
            );
            app_println!();
        }
        "trust" => {
            let Some(path) = crate::hooks::project_hooks_path().filter(|p| p.is_file()) else {
                app_println!(
                    "{}",
                    "No project hooks file (.flexorama/hooks.json) found.".yellow()
                );
                return Ok(());
            };
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            app_println!(
                "{} Trusting project hooks at {}",
                "🪝".cyan(),
                path.display().to_string().dimmed()
            );
            app_println!(
                "{}",
                "These commands will run automatically on hook events:".yellow()
            );
            app_println!("{}", content);
            match crate::hooks::trust_project_hooks(&path) {
                Ok(()) => app_println!(
                    "{} Project hooks trusted. They take effect in new sessions, and must be re-trusted if the file changes.",
                    "✓".green()
                ),
                Err(e) => app_eprintln!("{} Failed to trust hooks: {}", "✗".red(), e),
            }
        }
        "untrust" => {
            let Some(path) = crate::hooks::project_hooks_path() else {
                return Ok(());
            };
            match crate::hooks::untrust_project_hooks(&path) {
                Ok(true) => app_println!("{} Project hooks are no longer trusted.", "✓".green()),
                Ok(false) => app_println!("{}", "Project hooks were not trusted.".yellow()),
                Err(e) => app_eprintln!("{} Failed to update trust store: {}", "✗".red(), e),
            }
        }
        "events" => {
            app_println!("{}", "🪝 Available Hook Events".cyan().bold());
            app_println!();

            for event in HookEvent::all_events() {
                app_println!("  • {}", event.primary_name().cyan());
            }
            app_println!();
        }
        "help" => {
            print_hooks_help();
        }
        _ => {
            app_println!(
                "{} Unknown hooks command: {}. Use '/hooks help' for available commands.",
                "⚠️".yellow(),
                args[0]
            );
        }
    }

    Ok(())
}

pub async fn handle_slash_command(
    command: &str,
    agent: &mut Agent,
    mcp_manager: &McpManager,
    formatter: &formatter::CodeFormatter,
    stream: bool,
    tui: Option<&tui::Tui>,
) -> Result<bool> {
    let parts: Vec<&str> = command.trim().split(' ').collect();
    let cmd = parts[0];

    match cmd {
        "/help" => {
            print_help();
            Ok(true) // Command was handled
        }
        "/stats" | "/usage" => {
            print_usage_stats(agent);
            Ok(true) // Command was handled
        }
        "/context" => {
            agent.display_context();
            Ok(true) // Command was handled
        }
        "/provider" => {
            agent.display_provider();
            Ok(true)
        }
        "/model" => {
            let provider = agent.provider();
            let available_models = agent.get_available_models().await;
            let available: Vec<&str> = available_models.iter().map(|s| s.as_str()).collect();
            if parts.len() == 1 {
                app_println!("{}", "LLM Model".cyan().bold());
                app_println!("  Provider: {}", provider);
                app_println!("  Current: {}", agent.model());
                // Show first 10 models to avoid overwhelming output
                if !available.is_empty() {
                    let display_count = available.len().min(10);
                    app_println!("  Available (showing first {} of {}):", display_count, available.len());
                    for model in &available[..display_count] {
                        app_println!("    - {}", model);
                    }
                    if available.len() > 10 {
                        app_println!("    ... and {} more (use '/model list' to see all or '/model filter <term>' to search)", available.len() - 10);
                    }
                }
                app_println!("  Usage: /model <name> | /model list | /model pick | /model filter <term>");
                return Ok(true);
            }

            match parts[1] {
                "list" => {
                    app_println!("{}", "Available Models".cyan().bold());
                    app_println!("  Provider: {}", provider);
                    if available.is_empty() {
                        app_println!("  (no default models configured)");
                    } else {
                        // Check if there's a filter term after "list"
                        let filter_term = if parts.len() > 2 { Some(parts[2..].join(" ").to_lowercase()) } else { None };

                        let filtered: Vec<&str> = if let Some(ref term) = filter_term {
                            available.iter().filter(|m| m.to_lowercase().contains(term)).copied().collect()
                        } else {
                            available.clone()
                        };

                        if let Some(ref term) = filter_term {
                            app_println!("  Filter: '{}' ({} matches)", term, filtered.len());
                        }

                        if filtered.is_empty() {
                            app_println!("  {} No models match your filter", "💡".yellow());
                            if filter_term.is_some() {
                                app_println!("  Try: /model list (without filter)");
                            }
                        } else {
                            for model in &filtered {
                                app_println!("  - {}", model);
                            }
                        }
                    }
                }
                "pick" => {
                    if available.is_empty() {
                        app_println!(
                            "{} No default models configured for {}",
                            "💡".yellow(),
                            provider
                        );
                        return Ok(true);
                    }

                    // Check if there's a filter term after "pick"
                    let filter_term = if parts.len() > 2 { Some(parts[2..].join(" ").to_lowercase()) } else { None };
                    let filtered: Vec<&str> = if let Some(ref term) = filter_term {
                        available.iter().filter(|m| m.to_lowercase().contains(term)).copied().collect()
                    } else {
                        available.clone()
                    };

                    if filtered.is_empty() {
                        if let Some(ref term) = filter_term {
                            app_println!("{} No models match filter '{}'", "💡".yellow(), term);
                            app_println!("{} Try: /model pick (without filter)", "💡".blue());
                        }
                        return Ok(true);
                    }

                    if let Some(tui) = tui {
                        let options: Vec<String> =
                            filtered.iter().map(|model| model.to_string()).collect();
                        let prompt = if let Some(ref term) = filter_term {
                            format!("Select a model (filtered by '{}')", term)
                        } else {
                            "Select a model".to_string()
                        };
                        if let Some(index) = select_index_with_tui(
                            tui,
                            &prompt,
                            &options,
                            "Model pick cancelled.",
                        ) {
                            let new_model = options[index].clone();
                            agent.set_model(new_model.clone()).await?;
                            app_println!("{} Active model set to {}", "✅".green(), new_model);
                        }
                    } else {
                        let selected = Select::new()
                            .with_prompt(if filter_term.is_some() { "Select a model (filtered)" } else { "Select a model" })
                            .items(&filtered)
                            .default(0)
                            .interact_opt()?;
                        if let Some(index) = selected {
                            let new_model = filtered[index].to_string();
                            agent.set_model(new_model.clone()).await?;
                            app_println!("{} Active model set to {}", "✅".green(), new_model);
                        }
                    }
                }
                "filter" => {
                    // Shortcut for /model list with filter
                    if parts.len() < 3 {
                        app_println!("{} Usage: /model filter <search_term>", "💡".yellow());
                        app_println!("{} Examples:", "💡".blue());
                        app_println!("  /model filter claude");
                        app_println!("  /model filter gpt");
                        app_println!("  /model filter anthropic/");
                        return Ok(true);
                    }
                    let filter_term = parts[2..].join(" ").to_lowercase();
                    app_println!("{}", "Available Models (Filtered)".cyan().bold());
                    app_println!("  Provider: {}", provider);
                    app_println!("  Filter: '{}'", filter_term);
                    let filtered: Vec<&str> = available.iter().filter(|m| m.to_lowercase().contains(&filter_term)).copied().collect();
                    if filtered.is_empty() {
                        app_println!("  {} No models match your filter", "💡".yellow());
                        app_println!("  Try a different search term or use '/model list' to see all models");
                    } else {
                        app_println!("  Found {} matching model(s):", filtered.len());
                        for model in &filtered {
                            app_println!("  - {}", model);
                        }
                        app_println!();
                        app_println!("{} Use '/model pick {}' to interactively select from these models", "💡".blue(), filter_term);
                    }
                }
                _ => {
                    let new_model = parts[1..].join(" ");
                    if new_model.is_empty() {
                        app_println!("{} Usage: /model <name>", "💡".yellow());
                        return Ok(true);
                    }
                    agent.set_model(new_model.clone()).await?;
                    app_println!("{} Active model set to {}", "✅".green(), new_model);
                }
            }
            Ok(true)
        }
        "/search" => {
            let search_text = command.trim_start_matches("/search").trim();
            handle_search_command(agent, search_text, tui).await?;
            Ok(true)
        }
        "/resume" => {
            handle_resume_command(agent, tui).await?;
            Ok(true)
        }
        "/timeline" => {
            if let Err(e) =
                crate::time_travel_commands::handle_timeline_command(agent, &parts[1..]).await
            {
                app_eprintln!("{} {}", "✗".red(), e);
            }
            Ok(true)
        }
        "/rewind" => {
            if let Err(e) =
                crate::time_travel_commands::handle_rewind_command(agent, &parts[1..]).await
            {
                app_eprintln!("{} {}", "✗".red(), e);
            }
            Ok(true)
        }
        "/replay" => {
            // Interactive mode routes /replay through the normal response
            // pipeline (spinner, streaming, ESC); this is the fallback.
            let result = agent
                .continue_conversation(
                    None,
                    None,
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )
                .await;
            match result {
                Ok(response) => {
                    if let Err(e) = formatter.print_formatted(&response) {
                        app_eprintln!("{} formatting response: {}", "Error".red(), e);
                    }
                }
                Err(e) => app_eprintln!("{} {}", "✗".red(), e),
            }
            Ok(true)
        }
        "/clear" => {
            match agent.clear_conversation_keep_agents_md().await {
                Ok(_) => {
                    app_println!(
                        "{}",
                        "🧹 Conversation context cleared! (AGENTS.md preserved if it existed)"
                            .green()
                    );
                }
                Err(e) => {
                    app_eprintln!("{} Failed to clear context: {}", "✗".red(), e);
                }
            }
            Ok(true) // Command was handled
        }
        "/export" => {
            handle_export_command(agent).await?;
            Ok(true) // Command was handled
        }
        "/reset-stats" => {
            agent.reset_token_usage();
            app_println!("{}", "📊 Token usage statistics reset!".green());
            Ok(true) // Command was handled
        }
        "/mcp" => {
            handle_mcp_command(&parts[1..], mcp_manager).await?;
            // Force refresh MCP tools after any MCP command
            if let Err(e) = agent.force_refresh_mcp_tools().await {
                warn!("Failed to refresh MCP tools: {}", e);
            }
            Ok(true) // Command was handled
        }
        "/permissions" => {
            handle_permissions_command(&parts[1..], agent).await?;
            Ok(true) // Command was handled
        }
        "/file-permissions" => {
            handle_file_permissions_command(&parts[1..], agent).await?;
            Ok(true) // Command was handled
        }
        "/hooks" => {
            handle_hooks_command(&parts[1..])?;
            Ok(true) // Command was handled
        }
        "/effort" => {
            if parts.len() == 1 {
                app_println!("{}", "Reasoning Effort Level".cyan().bold());
                app_println!("  Current: {}", agent.effort());
                app_println!("  Usage: /effort <level>");
                app_println!("  Levels: low, medium, high");
                return Ok(true);
            }

            let level_str = parts[1];
            let effort_level = level_str.parse::<crate::config::EffortLevel>();
            match effort_level {
                Ok(level) => {
                    agent.set_effort(level).await?;
                    app_println!(
                        "{} Reasoning effort set to {}",
                        "✅".green(),
                        level
                    );
                }
                Err(e) => {
                    app_eprintln!("{} Invalid effort level: {}", "✗".red(), e);
                }
            }
            Ok(true) // Command was handled
        }
        "/plan" => {
            // Parse subcommand with splitn to preserve plan IDs containing whitespace
            let mut plan_parts = command.splitn(3, ' ');
            let _ = plan_parts.next(); // "/plan"
            let sub = plan_parts.next().unwrap_or("").trim();
            match sub {
                "on" => {
                    agent.set_plan_mode(true).await?;
                    app_println!(
                        "{} Plan mode enabled: generating read-only plans and saving them to the database.",
                        "✓".green()
                    );
                }
                "off" => {
                    agent.set_plan_mode(false).await?;
                    app_println!(
                        "{} Plan mode disabled: execution tools restored.",
                        "✓".green()
                    );
                }
                "run" => {
                    let plan_id_raw = plan_parts.next().unwrap_or("").trim();
                    if plan_id_raw.is_empty() {
                        app_println!("{} Usage: /plan run <plan_id>", "ℹ".yellow());
                        return Ok(true);
                    }
                    let plan_id = plan_id_raw;
                    app_println!("{} Loading plan {}...", "…".cyan(), plan_id);
                    let message = agent.load_plan_for_execution(plan_id).await?;
                    app_println!(
                        "{} Running saved plan {} (plan mode disabled for execution).",
                        "→".green(),
                        plan_id
                    );
                    let cancellation_flag = Arc::new(AtomicBool::new(false));
                    if stream {
                        let (streaming_state, stream_callback, spinner) =
                            create_streaming_renderer(formatter, None);
                        let response = agent
                            .process_message_with_stream(
                                &message,
                                Some(Arc::clone(&stream_callback)),
                                None,
                                cancellation_flag,
                            )
                            .await;
                        // Clear spinner if it's still showing (in case no chunks arrived)
                        if let Some(spinner) = spinner {
                            spinner.finish_and_clear();
                        }
                        if let Ok(mut renderer) = streaming_state.lock() {
                            if let Err(e) = renderer.finish() {
                                app_eprintln!("{} Streaming formatter error: {}", "Error".red(), e);
                            }
                        }
                        response?;
                    } else {
                        let spinner = create_spinner();
                        let response = agent.process_message(&message, cancellation_flag).await?;
                        spinner.finish_and_clear();
                        formatter.print_formatted(&response)?;
                    }
                }
                _ => {
                    app_println!(
                        "{} Unknown /plan command. Use '/plan on', '/plan off', or '/plan run <id>'.",
                        "ℹ".yellow()
                    );
                }
            }
            Ok(true)
        }
        "/agent" => {
            handle_agent_command(&parts[1..], agent, formatter, stream).await?;
            Ok(true)
        }
        "/skill" | "/skills" => {
            handle_skill_command(command, agent).await?;
            Ok(true)
        }
        "/exit" | "/quit" => {
            // Print final stats before exiting
            print_usage_stats(agent);
            app_println!("{}", "Goodbye! 👋".green());
            std::process::exit(0);
        }
        _ => {
            match custom_commands::render_custom_command_input(command).await {
                Ok(Some(rendered)) => {
                    if let Some(model) = rendered.command.model.clone() {
                        agent.set_model(model).await?;
                    }
                    let cancellation_flag = Arc::new(AtomicBool::new(false));
                    if stream {
                        let (streaming_state, stream_callback, spinner) =
                            create_streaming_renderer(formatter, None);
                        let response = agent
                            .process_message_with_stream(
                                &rendered.message,
                                Some(Arc::clone(&stream_callback)),
                                None,
                                cancellation_flag,
                            )
                            .await;
                        // Clear spinner if it's still showing (in case no chunks arrived)
                        if let Some(spinner) = spinner {
                            spinner.finish_and_clear();
                        }
                        if let Ok(mut renderer) = streaming_state.lock() {
                            if let Err(e) = renderer.finish() {
                                app_eprintln!("{} Streaming formatter error: {}", "Error".red(), e);
                            }
                        }
                        response?;
                    } else {
                        let spinner = create_spinner();
                        let response = agent
                            .process_message(&rendered.message, cancellation_flag)
                            .await?;
                        spinner.finish_and_clear();
                        formatter.print_formatted(&response)?;
                    }
                    Ok(true)
                }
                Ok(None) => {
                    app_println!(
                        "{} Unknown command: {}. Type /help for available commands.",
                        "⚠️".yellow(),
                        cmd
                    );
                    Ok(true) // Command was handled (as unknown)
                }
                Err(e) => {
                    app_println!("{} {}", "⚠️".yellow(), e);
                    Ok(true)
                }
            }
        }
    }
}

pub async fn handle_skill_command(command: &str, agent: &mut Agent) -> Result<()> {
    let mut parts = command.trim().splitn(3, ' ');
    let _ = parts.next(); // /skill
    let sub = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();

    if sub.is_empty() || sub == "help" {
        print_skill_help();
        return Ok(());
    }

    match sub {
        "list" => {
            let skills = agent.list_skills().await?;
            if skills.is_empty() {
                app_println!("{}", "No skills found.".yellow());
                return Ok(());
            }

            let active_skills = agent.get_active_skills();
            app_println!("{}", "🛠️ Skills".cyan().bold());
            app_println!();
            let mut skills_sorted = skills;
            skills_sorted.sort_by(|a, b| a.name.cmp(&b.name));
            for skill in skills_sorted {
                let status = if active_skills.contains(&skill.name) {
                    "? Active".green().to_string()
                } else {
                    "❌ Inactive".yellow().to_string()
                };
                app_println!("  {} {} ({})", "Skill:".bold(), skill.name.cyan(), status);
                if !skill.description.is_empty() {
                    app_println!("    {}", skill.description);
                }
                if !skill.tags.is_empty() {
                    app_println!("    Tags: {}", skill.tags.join(", "));
                }
                app_println!();
            }
        }
        "create" => {
            if rest.is_empty() {
                app_println!(
                    "{} Usage: /skill create <name> <description>",
                    "💡".yellow()
                );
                return Ok(());
            }

            let mut args = rest.splitn(2, ' ');
            let name = args.next().unwrap_or("").trim();
            let description = args.next().unwrap_or("").trim();
            if name.is_empty() || description.is_empty() {
                app_println!(
                    "{} Usage: /skill create <name> <description>",
                    "💡".yellow()
                );
                return Ok(());
            }

            let now = chrono::Utc::now();
            let skill = crate::skill::Skill {
                name: name.to_string(),
                description: description.to_string(),
                content: "## Instructions\n\nDescribe how to use this skill.\n".to_string(),
                allowed_tools: std::collections::HashSet::new(),
                denied_tools: std::collections::HashSet::new(),
                model: None,
                temperature: None,
                max_tokens: None,
                tags: Vec::new(),
                references: Vec::new(),
                created_at: now,
                updated_at: now,
            };

            agent.create_skill(skill).await?;
            app_println!("{} Created skill: {}", "?".green(), name.cyan());
            if let Err(e) = agent.activate_skill(name).await {
                warn!("Failed to activate skill '{}': {}", name, e);
            }
        }
        "update" => {
            if rest.is_empty() {
                app_println!("{} Usage: /skill update <path-to-SKILL.md>", "💡".yellow());
                return Ok(());
            }

            let input_path = Path::new(rest);
            let skill_path = if input_path.is_dir() {
                input_path.join("SKILL.md")
            } else {
                input_path.to_path_buf()
            };

            let content = async_fs::read_to_string(&skill_path).await?;
            let skill = crate::skill::Skill::from_markdown(&content)?;
            let skill_name = skill.name.clone();
            agent.update_skill(skill).await?;
            app_println!("{} Updated skill: {}", "?".green(), skill_name.cyan());
        }
        "delete" => {
            if rest.is_empty() {
                app_println!("{} Usage: /skill delete <name>", "💡".yellow());
                return Ok(());
            }
            agent.delete_skill(rest).await?;
            app_println!("{} Deleted skill: {}", "?".green(), rest.cyan());
        }
        "deactivate" => {
            if rest.is_empty() {
                app_println!("{} Usage: /skill deactivate <name>", "💡".yellow());
                return Ok(());
            }
            agent.deactivate_skill(rest).await?;
        }
        _ => {
            app_println!(
                "{} Unknown /skill command. Use '/skill help' for options.",
                "💡".yellow()
            );
        }
    }

    Ok(())
}

/// Handle MCP commands
pub async fn handle_mcp_command(args: &[&str], mcp_manager: &McpManager) -> Result<()> {
    if args.is_empty() {
        print_mcp_help();
        return Ok(());
    }

    match args[0] {
        "list" => match mcp_manager.list_servers().await {
            Ok(servers) => {
                app_println!("{}", "🔌 MCP Servers".cyan().bold());
                app_println!();
                if servers.is_empty() {
                    app_println!("{}", "No MCP servers configured.".yellow());
                    return Ok(());
                }

                for (name, config, connected) in servers {
                    let status = if connected {
                        "✅ Connected".green().to_string()
                    } else if config.enabled {
                        "❌ Disconnected".red().to_string()
                    } else {
                        "⏸️ Disabled".yellow().to_string()
                    };

                    app_println!("{} {} ({})", "Server:".bold(), name.cyan(), status);

                    if let Some(command) = &config.command {
                        app_println!("  Command: {}", command);
                    }
                    if let Some(args) = &config.args {
                        app_println!("  Args: {}", args.join(" "));
                    }
                    if let Some(url) = &config.url {
                        app_println!("  URL: {}", url);
                    }

                    if connected {
                        if let Ok(tools) = mcp_manager.get_all_tools().await {
                            let server_tools: Vec<_> = tools
                                .iter()
                                .filter(|(server_name, _)| server_name == &name)
                                .collect();
                            app_println!("  Tools: {} available", server_tools.len());
                        }
                    }
                    app_println!();
                }
            }
            Err(e) => {
                app_eprintln!("{} Failed to list MCP servers: {}", "✗".red(), e);
            }
        },
        "connect" => {
            if args.len() < 2 {
                app_println!("{} Usage: /mcp connect <server_name>", "⚠️".yellow());
                return Ok(());
            }

            app_println!(
                "{} Connecting to MCP server: {}",
                "🔌".blue(),
                args[1].cyan()
            );

            match mcp_manager.connect_server(args[1]).await {
                Ok(_) => {
                    app_println!(
                        "{} Successfully connected to MCP server: {}",
                        "✅".green(),
                        args[1].cyan()
                    );

                    // Try to list available tools
                    match mcp_manager.get_all_tools().await {
                        Ok(tools) => {
                            let server_tools: Vec<_> = tools
                                .iter()
                                .filter(|(server_name, _)| server_name == args[1])
                                .collect();
                            if !server_tools.is_empty() {
                                app_println!(
                                    "{} Available tools: {}",
                                    "🛠️".blue(),
                                    server_tools.len()
                                );
                                for (_, tool) in server_tools {
                                    app_println!(
                                        "  - {} {}",
                                        tool.name.bold(),
                                        tool.description
                                            .as_ref()
                                            .unwrap_or(&"".to_string())
                                            .dimmed()
                                    );
                                }
                            }
                        }
                        Err(_) => {
                            app_println!("{} Connected but failed to list tools", "⚠️".yellow());
                        }
                    }
                }
                Err(e) => {
                    app_eprintln!(
                        "{} Failed to connect to MCP server '{}': {}",
                        "✗".red(),
                        args[1],
                        e
                    );
                    app_println!("{} Troubleshooting:", "💡".yellow());
                    app_println!("  1. Check if the server is properly configured: /mcp list");
                    app_println!("  2. Verify the command/URL is correct");
                    app_println!("  3. Ensure all dependencies are installed");
                    app_println!("  4. Check network connectivity for WebSocket servers");
                    app_println!("  5. Try reconnecting: /mcp reconnect {}", args[1]);
                }
            }
        }
        "disconnect" => {
            if args.len() < 2 {
                app_println!("{} Usage: /mcp disconnect <server_name>", "⚠️".yellow());
                return Ok(());
            }

            match mcp_manager.disconnect_server(args[1]).await {
                Ok(_) => {
                    app_println!(
                        "{} Disconnected from MCP server: {}",
                        "🔌".yellow(),
                        args[1].cyan()
                    );
                }
                Err(e) => {
                    app_eprintln!(
                        "{} Failed to disconnect from MCP server '{}': {}",
                        "✗".red(),
                        args[1],
                        e
                    );
                }
            }
        }
        "reconnect" => {
            if args.len() < 2 {
                app_println!("{} Usage: /mcp reconnect <server_name>", "⚠️".yellow());
                return Ok(());
            }

            match mcp_manager.reconnect_server(args[1]).await {
                Ok(_) => {
                    app_println!(
                        "{} Reconnected to MCP server: {}",
                        "🔄".blue(),
                        args[1].cyan()
                    );
                }
                Err(e) => {
                    app_eprintln!(
                        "{} Failed to reconnect to MCP server '{}': {}",
                        "✗".red(),
                        args[1],
                        e
                    );
                }
            }
        }
        "tools" => match mcp_manager.get_all_tools().await {
            Ok(tools) => {
                app_println!("{}", "🛠️  MCP Tools".cyan().bold());
                app_println!();

                if tools.is_empty() {
                    app_println!(
                        "{}",
                        "No MCP tools available. Connect to a server first.".yellow()
                    );
                    return Ok(());
                }

                let mut by_server = std::collections::HashMap::new();
                for (server_name, tool) in tools {
                    by_server
                        .entry(server_name)
                        .or_insert_with(Vec::new)
                        .push(tool);
                }

                for (server_name, server_tools) in by_server {
                    app_println!("{} {}:", "Server:".bold(), server_name.cyan());
                    for tool in server_tools {
                        app_println!("  🛠️  {}", tool.name.bold());
                        if let Some(description) = &tool.description {
                            app_println!("     {}", description.dimmed());
                        }
                    }
                    app_println!();
                }
            }
            Err(e) => {
                app_eprintln!("{} Failed to list MCP tools: {}", "✗".red(), e);
            }
        },
        "add" => {
            if args.len() < 4 {
                app_println!(
                    "{} Usage: /mcp add <name> stdio <command> [args...]",
                    "⚠️".yellow()
                );
                app_println!("{} Usage: /mcp add <name> ws <url>", "⚠️".yellow());
                app_println!("{} Usage: /mcp add <name> http <url>", "⚠️".yellow());
                app_println!();
                app_println!("{}", "Examples:".green().bold());
                app_println!(
                    "  /mcp add myserver stdio npx -y @modelcontextprotocol/server-filesystem"
                );
                app_println!("  /mcp add websocket ws://localhost:8080");
                app_println!("  /mcp add linear http https://mcp.linear.app/mcp");
                return Ok(());
            }

            let name = args[1];
            let connection_type = args[2];

            if connection_type == "stdio" {
                let command = args[3];
                let server_args: Vec<String> = args[4..].iter().map(|s| s.to_string()).collect();

                // Validate that we have a proper command
                if command.is_empty() {
                    app_println!("{} Command cannot be empty", "⚠️".yellow());
                    return Ok(());
                }

                let server_config = crate::mcp::McpServerConfig {
                    name: name.to_string(),
                    command: Some(command.to_string()),
                    args: if server_args.is_empty() {
                        None
                    } else {
                        Some(server_args)
                    },
                    url: None,
                    env: None,
                    auth: None,
                    enabled: true,
                };

                app_println!("{} Adding MCP server: {}", "🔧".blue(), name.cyan());
                app_println!("  Command: {}", command);
                if !args[4..].is_empty() {
                    app_println!("  Args: {}", args[4..].join(" "));
                }

                match mcp_manager.add_server(name, server_config).await {
                    Ok(_) => {
                        app_println!(
                            "{} Successfully added MCP server: {}",
                            "✅".green(),
                            name.cyan()
                        );
                        app_println!(
                            "{} Use '/mcp connect {}' to connect to this server",
                            "💡".blue(),
                            name
                        );
                    }
                    Err(e) => {
                        app_eprintln!("{} Failed to add MCP server '{}': {}", "✗".red(), name, e);
                        app_println!("{} Common issues:", "💡".yellow());
                        app_println!("  - Command '{}' not found or not executable", command);
                        app_println!("  - Missing dependencies (e.g., Node.js, npm, npx)");
                        app_println!("  - Network connectivity issues");
                        app_println!("  - Insufficient permissions");
                    }
                }
            } else if connection_type == "ws"
                || connection_type == "websocket"
                || connection_type == "http"
                || connection_type == "https"
            {
                let url = args[3];

                // Basic URL validation
                if !url.starts_with("ws://")
                    && !url.starts_with("wss://")
                    && !url.starts_with("http://")
                    && !url.starts_with("https://")
                {
                    app_println!(
                        "{} URL must start with ws://, wss://, http://, or https://",
                        "⚠️".yellow()
                    );
                    return Ok(());
                }

                let server_config = crate::mcp::McpServerConfig {
                    name: name.to_string(),
                    command: None,
                    args: None,
                    url: Some(url.to_string()),
                    env: None,
                    auth: None,
                    enabled: true,
                };

                app_println!("{} Adding MCP server: {}", "🔧".blue(), name.cyan());
                app_println!("  URL: {}", url);

                match mcp_manager.add_server(name, server_config).await {
                    Ok(_) => {
                        app_println!(
                            "{} Successfully added MCP server: {}",
                            "✅".green(),
                            name.cyan()
                        );
                        app_println!(
                            "{} Use '/mcp connect {}' to connect to this server",
                            "💡".blue(),
                            name
                        );
                    }
                    Err(e) => {
                        app_eprintln!("{} Failed to add MCP server '{}': {}", "✗".red(), name, e);
                    }
                }
            } else {
                app_println!(
                    "{} Connection type must be 'stdio', 'ws', or 'http'",
                    "⚠️".yellow()
                );
                app_println!("{} Available types:", "💡".blue());
                app_println!("  - stdio: For command-line based MCP servers");
                app_println!("  - ws: For WebSocket-based MCP servers");
                app_println!("  - http: For HTTP-based MCP servers");
            }
        }
        "remove" => {
            if args.len() < 2 {
                app_println!("{} Usage: /mcp remove <server_name>", "⚠️".yellow());
                return Ok(());
            }

            match mcp_manager.remove_server(args[1]).await {
                Ok(_) => {
                    app_println!("{} Removed MCP server: {}", "🗑️".red(), args[1].cyan());
                }
                Err(e) => {
                    app_eprintln!(
                        "{} Failed to remove MCP server '{}': {}",
                        "✗".red(),
                        args[1],
                        e
                    );
                }
            }
        }
        "connect-all" => match mcp_manager.connect_all_enabled().await {
            Ok(_) => {
                app_println!(
                    "{} Attempted to connect to all enabled MCP servers",
                    "🔄".blue()
                );
            }
            Err(e) => {
                app_eprintln!("{} Failed to connect to MCP servers: {}", "✗".red(), e);
            }
        },
        "test" => {
            if args.len() < 2 {
                app_println!("{} Usage: /mcp test <command>", "⚠️".yellow());
                app_println!(
                    "{} Test if a command is available and executable",
                    "💡".blue()
                );
                return Ok(());
            }

            let command = args[1];
            app_println!("{} Testing command: {}", "🧪".blue(), command.cyan());

            // Try to run the command with --version or --help to test if it exists
            let test_args = if command == "npx" {
                vec!["--version".to_string()]
            } else {
                vec!["--version".to_string()]
            };

            match tokio::process::Command::new(command)
                .args(&test_args)
                .output()
                .await
            {
                Ok(output) => {
                    if output.status.success() {
                        app_println!(
                            "{} Command '{}' is available and executable",
                            "✅".green(),
                            command
                        );
                        if !output.stdout.is_empty() {
                            let version = String::from_utf8_lossy(&output.stdout);
                            app_println!("  Version: {}", version.trim());
                        }
                    } else {
                        app_println!(
                            "{} Command '{}' exists but failed to execute",
                            "⚠️".yellow(),
                            command
                        );
                        if !output.stderr.is_empty() {
                            let error = String::from_utf8_lossy(&output.stderr);
                            app_println!("  Error: {}", error.trim());
                        }
                    }
                }
                Err(e) => {
                    app_println!(
                        "{} Command '{}' not found or not executable",
                        "✗".red(),
                        command
                    );
                    app_println!("  Error: {}", e);
                    app_println!("{} Suggestions:", "💡".blue());
                    app_println!("  - Install the command/tool if missing");
                    app_println!("  - Check if the command is in your PATH");
                    app_println!("  - Use the full path to the command");
                }
            }
        }
        "disconnect-all" => match mcp_manager.disconnect_all().await {
            Ok(_) => {
                app_println!("{} Disconnected from all MCP servers", "🔌".yellow());
            }
            Err(e) => {
                app_eprintln!("{} Failed to disconnect from MCP servers: {}", "✗".red(), e);
            }
        },
        _ => {
            app_println!("{} Unknown MCP command: {}", "⚠️".yellow(), args[0]);
            print_mcp_help();
        }
    }

    Ok(())
}

/// Print usage statistics
pub fn print_usage_stats(agent: &Agent) {
    let usage = agent.get_token_usage();
    app_println!("{}", "📊 Token Usage Statistics".cyan().bold());
    app_println!();
    app_println!("{}", "Request Summary:".green().bold());
    app_println!("  Requests made: {}", usage.request_count);
    app_println!();
    app_println!("{}", "Token Usage:".green().bold());
    app_println!("  Input tokens:  {}", usage.total_input_tokens);
    app_println!("  Output tokens: {}", usage.total_output_tokens);
    app_println!("  Total tokens: {}", usage.total_tokens());
    app_println!();

    if usage.request_count > 0 {
        let avg_input = usage.total_input_tokens as f64 / usage.request_count as f64;
        let avg_output = usage.total_output_tokens as f64 / usage.request_count as f64;
        let avg_total = usage.total_tokens() as f64 / usage.request_count as f64;

        app_println!("{}", "Average per request:".green().bold());
        app_println!("  Input tokens:  {:.1}", avg_input);
        app_println!("  Output tokens: {:.1}", avg_output);
        app_println!("  Total tokens: {:.1}", avg_total);
        app_println!();
    }
}

/// Create a progress spinner for API calls
pub fn create_spinner() -> ProgressBar {
    if crate::output::is_tui_active() {
        return ProgressBar::hidden();
    }
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::default_spinner()
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"])
            .template("{spinner:.green} {msg}")
            .unwrap(),
    );
    spinner.set_message("Thinking...");
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));
    spinner
}

/// Handle permissions commands
pub async fn handle_permissions_command(args: &[&str], agent: &mut Agent) -> Result<()> {
    use crate::security::PermissionResult;

    if args.is_empty() {
        // Display current permissions with full details
        let security_manager_ref = agent.get_bash_security_manager().clone();
        let security_manager = security_manager_ref.read().await;
        security_manager.display_permissions();
        return Ok(());
    }

    match args[0] {
        "show" | "list" => {
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let security_manager = security_manager_ref.read().await;
            security_manager.display_permissions();
        }
        "test" => {
            if args.len() < 2 {
                app_println!("{} Usage: /permissions test <command>", "⚠️".yellow());
                return Ok(());
            }

            let command = args[1..].join(" ");
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let security_manager = security_manager_ref.read().await;

            match security_manager.check_command_permission(&command) {
                PermissionResult::Allowed => {
                    app_println!("{} Command '{}' is ALLOWED", "✅".green(), command);
                }
                PermissionResult::Denied => {
                    app_println!("{} Command '{}' is DENIED", "❌".red(), command);
                }
                PermissionResult::RequiresPermission => {
                    app_println!(
                        "{} Command '{}' requires permission",
                        "❓".yellow(),
                        command
                    );
                }
            }
        }
        "allow" => {
            if args.len() < 2 {
                app_println!(
                    "{} Usage: /permissions allow <command_pattern>",
                    "⚠️".yellow()
                );
                app_println!("{} Examples:", "💡".blue());
                app_println!("  /permissions allow 'git *'");
                app_println!("  /permissions allow 'cargo test'");
                app_println!("  /permissions allow 'ls -la'");
                return Ok(());
            }

            let command = args[1..].join(" ");
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;

            security_manager.add_to_allowlist(command.clone());
            app_println!("{} Added '{}' to allowlist", "✅".green(), command);

            // Save to config
            if let Err(e) = save_permissions_to_config(&agent).await {
                app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
            }
        }
        "deny" => {
            if args.len() < 2 {
                app_println!(
                    "{} Usage: /permissions deny <command_pattern>",
                    "⚠️".yellow()
                );
                app_println!("{} Examples:", "💡".blue());
                app_println!("  /permissions deny 'rm *'");
                app_println!("  /permissions deny 'sudo *'");
                app_println!("  /permissions deny 'format'");
                return Ok(());
            }

            let command = args[1..].join(" ");
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;

            security_manager.add_to_denylist(command.clone());
            app_println!("{} Added '{}' to denylist", "❌".red(), command);

            // Save to config
            if let Err(e) = save_permissions_to_config(&agent).await {
                app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
            }
        }
        "remove-allow" => {
            if args.len() < 2 {
                app_println!(
                    "{} Usage: /permissions remove-allow <command_pattern>",
                    "⚠️".yellow()
                );
                return Ok(());
            }

            let command = args[1..].join(" ");
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;

            if security_manager.remove_from_allowlist(&command) {
                app_println!("{} Removed '{}' from allowlist", "🗑️".yellow(), command);

                // Save to config
                if let Err(e) = save_permissions_to_config(&agent).await {
                    app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
                }
            } else {
                app_println!(
                    "{} Command '{}' not found in allowlist",
                    "⚠️".yellow(),
                    command
                );
            }
        }
        "remove-deny" => {
            if args.len() < 2 {
                app_println!(
                    "{} Usage: /permissions remove-deny <command_pattern>",
                    "⚠️".yellow()
                );
                return Ok(());
            }

            let command = args[1..].join(" ");
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;

            if security_manager.remove_from_denylist(&command) {
                app_println!("{} Removed '{}' from denylist", "🗑️".yellow(), command);

                // Save to config
                if let Err(e) = save_permissions_to_config(&agent).await {
                    app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
                }
            } else {
                app_println!(
                    "{} Command '{}' not found in denylist",
                    "⚠️".yellow(),
                    command
                );
            }
        }
        "enable" => {
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;
            let mut security = security_manager.get_security().clone();
            security.enabled = true;
            security_manager.update_security(security);
            app_println!("{} Bash security enabled", "✅".green());

            // Save to config
            if let Err(e) = save_permissions_to_config(&agent).await {
                app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
            }
        }
        "disable" => {
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;
            let mut security = security_manager.get_security().clone();
            security.enabled = false;
            security_manager.update_security(security);
            app_println!("{} Bash security disabled", "⚠️".yellow());
            app_println!(
                "{} Warning: This allows any bash command to be executed!",
                "⚠️".red().bold()
            );

            // Save to config
            if let Err(e) = save_permissions_to_config(&agent).await {
                app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
            }
        }
        "ask-on" => {
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;
            let mut security = security_manager.get_security().clone();
            security.ask_for_permission = true;
            security_manager.update_security(security);
            app_println!("{} Ask for permission enabled", "✅".green());

            // Save to config
            if let Err(e) = save_permissions_to_config(&agent).await {
                app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
            }
        }
        "ask-off" => {
            let security_manager_ref = agent.get_bash_security_manager().clone();
            let mut security_manager = security_manager_ref.write().await;
            let mut security = security_manager.get_security().clone();
            security.ask_for_permission = false;
            security_manager.update_security(security);
            app_println!("{} Ask for permission disabled", "⚠️".yellow());
            app_println!("{} Unknown commands will be denied by default", "⚠️".red());

            // Save to config
            if let Err(e) = save_permissions_to_config(&agent).await {
                app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
            }
        }
        "help" => {
            print_permissions_help();
        }
        _ => {
            app_println!("{} Unknown permissions command: {}", "⚠️".yellow(), args[0]);
            app_println!("{} Available commands:", "💡".yellow());
            app_println!("  /permissions                - Show current permissions");
            app_println!("  /permissions help          - Show permissions help");
            app_println!("  /permissions test <cmd>    - Test if a command is allowed");
            app_println!("  /permissions allow <cmd>   - Add command to allowlist");
            app_println!("  /permissions deny <cmd>    - Add command to denylist");
            app_println!("  /permissions remove-allow <cmd> - Remove from allowlist");
            app_println!("  /permissions remove-deny <cmd> - Remove from denylist");
            app_println!("  /permissions enable        - Enable bash security");
            app_println!("  /permissions disable       - Disable bash security");
            app_println!("  /permissions ask-on        - Enable asking for permission");
            app_println!("  /permissions ask-off       - Disable asking for permission");
        }
    }

    Ok(())
}

/// Save current permissions to unified config file
async fn save_permissions_to_config(agent: &Agent) -> Result<()> {
    use crate::config::Config;

    // Load existing config to preserve other settings
    let mut existing_config = Config::load(None).await?;

    // Get current security settings from agent
    let updated_config = agent.get_config_for_save().await;

    // Update only the bash_security settings
    existing_config.bash_security = updated_config.bash_security;

    // Save the updated config
    match existing_config.save(None).await {
        Ok(_) => {
            app_println!("{} Permissions saved to unified config", "💾".blue());
        }
        Err(e) => {
            app_println!("{} Failed to save permissions: {}", "⚠️".yellow(), e);
        }
    }

    Ok(())
}

/// Handle file permissions commands
pub async fn handle_file_permissions_command(args: &[&str], agent: &mut Agent) -> Result<()> {
    use crate::security::FilePermissionResult;

    if args.is_empty() {
        // Display current file permissions with full details
        let file_security_manager_ref = agent.get_file_security_manager().clone();
        let file_security_manager = file_security_manager_ref.read().await;
        file_security_manager.display_file_permissions();
        return Ok(());
    }

    match args[0] {
        "show" | "list" => {
            let file_security_manager_ref = agent.get_file_security_manager().clone();
            let file_security_manager = file_security_manager_ref.read().await;
            file_security_manager.display_file_permissions();
        }
        "test" => {
            if args.len() < 3 {
                app_println!(
                    "{} Usage: /file-permissions test <operation> <path>",
                    "⚠️".yellow()
                );
                app_println!(
                    "{} Operations: write_file, edit_file, delete_file, create_directory",
                    "💡".blue()
                );
                return Ok(());
            }

            let operation = args[1];
            let path = args[2..].join(" ");
            let file_security_manager_ref = agent.get_file_security_manager().clone();
            let mut file_security_manager = file_security_manager_ref.write().await;

            match file_security_manager.check_file_permission(operation, &path) {
                FilePermissionResult::Allowed => {
                    app_println!(
                        "{} File operation '{}' on '{}' is ALLOWED",
                        "✅".green(),
                        operation,
                        path
                    );
                }
                FilePermissionResult::Denied => {
                    app_println!(
                        "{} File operation '{}' on '{}' is DENIED",
                        "❌".red(),
                        operation,
                        path
                    );
                }
                FilePermissionResult::RequiresPermission => {
                    app_println!(
                        "{} File operation '{}' on '{}' requires permission",
                        "❓".yellow(),
                        operation,
                        path
                    );
                }
            }
        }
        "enable" => {
            let file_security_manager_ref = agent.get_file_security_manager().clone();
            let mut file_security_manager = file_security_manager_ref.write().await;
            let mut security = file_security_manager.get_file_security().clone();
            security.enabled = true;
            file_security_manager.update_file_security(security);
            app_println!("{} File security enabled", "✅".green());

            // Save to config
            if let Err(e) = save_file_permissions_to_config(&agent).await {
                app_println!("{} Failed to save file permissions: {}", "⚠️".yellow(), e);
            }
        }
        "disable" => {
            let file_security_manager_ref = agent.get_file_security_manager().clone();
            let mut file_security_manager = file_security_manager_ref.write().await;
            let mut security = file_security_manager.get_file_security().clone();
            security.enabled = false;
            file_security_manager.update_file_security(security);
            app_println!("{} File security disabled", "⚠️".yellow());
            app_println!(
                "{} Warning: This allows any file operation to be executed!",
                "⚠️".red().bold()
            );

            // Save to config
            if let Err(e) = save_file_permissions_to_config(&agent).await {
                app_println!("{} Failed to save file permissions: {}", "⚠️".yellow(), e);
            }
        }
        "ask-on" => {
            let file_security_manager_ref = agent.get_file_security_manager().clone();
            let mut file_security_manager = file_security_manager_ref.write().await;
            let mut security = file_security_manager.get_file_security().clone();
            security.ask_for_permission = true;
            file_security_manager.update_file_security(security);
            app_println!("{} Ask for file permission enabled", "✅".green());

            // Save to config
            if let Err(e) = save_file_permissions_to_config(&agent).await {
                app_println!("{} Failed to save file permissions: {}", "⚠️".yellow(), e);
            }
        }
        "ask-off" => {
            let file_security_manager_ref = agent.get_file_security_manager().clone();
            let mut file_security_manager = file_security_manager_ref.write().await;
            let mut security = file_security_manager.get_file_security().clone();
            security.ask_for_permission = false;
            file_security_manager.update_file_security(security);
            app_println!("{} Ask for file permission disabled", "⚠️".yellow());
            app_println!(
                "{} All file operations will be allowed by default",
                "⚠️".red()
            );

            // Save to config
            if let Err(e) = save_file_permissions_to_config(&agent).await {
                app_println!("{} Failed to save file permissions: {}", "⚠️".yellow(), e);
            }
        }
        "reset-session" => {
            let file_security_manager_ref = agent.get_file_security_manager().clone();
            let mut file_security_manager = file_security_manager_ref.write().await;
            file_security_manager.reset_session_permissions();
            app_println!("{} Session file permissions reset", "🔄".blue());
            app_println!(
                "{} File operations will require permission again",
                "💡".blue()
            );
        }
        "help" => {
            print_file_permissions_help();
        }
        _ => {
            app_println!(
                "{} Unknown file permissions command: {}",
                "⚠️".yellow(),
                args[0]
            );
            app_println!("{} Available commands:", "💡".yellow());
            app_println!("  /file-permissions                - Show current file permissions");
            app_println!("  /file-permissions help          - Show file permissions help");
            app_println!(
                "  /file-permissions test <op> <path> - Test if file operation is allowed"
            );
            app_println!("  /file-permissions enable        - Enable file security");
            app_println!("  /file-permissions disable       - Disable file security");
            app_println!("  /file-permissions ask-on        - Enable asking for permission");
            app_println!("  /file-permissions ask-off       - Disable asking for permission");
            app_println!("  /file-permissions reset-session - Reset session permissions");
        }
    }

    Ok(())
}

/// Save current file permissions to unified config file
async fn save_file_permissions_to_config(agent: &Agent) -> Result<()> {
    use crate::config::Config;

    // Load existing config to preserve other settings
    let mut existing_config = Config::load(None).await?;

    // Get current file security settings from agent
    let file_security_manager_ref = agent.get_file_security_manager().clone();
    let file_security_manager = file_security_manager_ref.read().await;
    let updated_file_security = file_security_manager.get_file_security().clone();

    // Update only the file_security settings
    existing_config.file_security = updated_file_security;

    // Save the updated config
    match existing_config.save(None).await {
        Ok(_) => {
            app_println!("{} File permissions saved to unified config", "💾".blue());
        }
        Err(e) => {
            app_println!("{} Failed to save file permissions: {}", "⚠️".yellow(), e);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_line_short_line() {
        let line = "Short line";
        let result = truncate_line(line, 50);
        assert_eq!(result, "Short line");
    }

    #[test]
    fn test_truncate_line_long_line() {
        let line = "This is a very long line that should be truncated to fit within the maximum character limit";
        let result = truncate_line(line, 50);
        assert_eq!(result.len(), 53); // 50 + "..."
        assert!(result.ends_with("..."));
    }

    #[test]
    fn test_truncate_line_exact_length() {
        let line = "12345678901234567890123456789012345678901234567890"; // Exactly 50 chars
        let result = truncate_line(line, 50);
        assert_eq!(result, line);
    }

    #[test]
    fn test_truncate_line_empty() {
        let line = "";
        let result = truncate_line(line, 50);
        assert_eq!(result, "");
    }

    #[test]
    fn test_build_message_preview_empty() {
        let messages: Vec<crate::database::Message> = vec![];
        let result = build_message_preview(&messages);
        assert_eq!(result, "(no messages)");
    }

    #[test]
    fn test_format_resume_option() {
        let conversation = crate::database::Conversation {
            id: "test-id".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            system_prompt: None,
            model: "test-model".to_string(),
            subagent: None,
            total_tokens: 300,
            request_count: 5,
        };
        let preview = "Test preview";
        let result = format_resume_option(&conversation, preview);

        // Should contain date and preview, single line
        assert!(result.contains("Test preview"));
        assert!(result.contains(" · ")); // separator
        assert!(!result.contains('\n')); // single line
    }

    #[test]
    fn test_build_message_preview_with_messages() {
        let messages = vec![
            crate::database::Message {
                id: "msg-1".to_string(),
                role: "user".to_string(),
                content: "Hello, how are you?".to_string(),
                created_at: chrono::Utc::now(),
            },
            crate::database::Message {
                id: "msg-2".to_string(),
                role: "assistant".to_string(),
                content: "I'm doing great, thanks for asking!".to_string(),
                created_at: chrono::Utc::now(),
            },
        ];

        let result = build_message_preview(&messages);
        // Preview should contain the first message content
        assert!(result.contains("Hello"));
    }

    #[test]
    fn test_truncate_line_unicode() {
        let line = "Hello 世界! This is a test with unicode characters.";
        let result = truncate_line(line, 20);
        // Unicode characters may take more bytes, so just check it's truncated
        assert!(result.ends_with("..."));
        assert!(result.len() > 20); // Should have ... appended
    }

    #[test]
    fn test_truncate_line_single_char() {
        let line = "A";
        let result = truncate_line(line, 50);
        assert_eq!(result, "A");
    }

    #[tokio::test]
    async fn test_handle_shell_command_empty() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;

        // Empty command should return error
        let result = handle_shell_command("!", &mut agent).await;
        assert!(result.is_ok()); // Should handle gracefully
    }

    #[tokio::test]
    async fn test_handle_shell_command_with_command() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;

        // Echo command should work
        let result = handle_shell_command("!echo test", &mut agent).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_agent_command_no_args() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();

        // No arguments should show help
        let result = handle_agent_command(&[], &mut agent, &formatter, false).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_agent_command_list() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();

        let result = handle_agent_command(&["list"], &mut agent, &formatter, false).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_slash_command_help() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result =
            handle_slash_command("/help", &mut agent, &mcp_manager, &formatter, false, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_slash_command_stats() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result =
            handle_slash_command("/stats", &mut agent, &mcp_manager, &formatter, false, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_slash_command_usage() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result =
            handle_slash_command("/usage", &mut agent, &mcp_manager, &formatter, false, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_slash_command_context() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result = handle_slash_command(
            "/context",
            &mut agent,
            &mcp_manager,
            &formatter,
            false,
            None,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_slash_command_clear() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result =
            handle_slash_command("/clear", &mut agent, &mcp_manager, &formatter, false, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_slash_command_reset_stats() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;
        let formatter = crate::formatter::CodeFormatter::new().unwrap();
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result = handle_slash_command(
            "/reset-stats",
            &mut agent,
            &mcp_manager,
            &formatter,
            false,
            None,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_skill_command_list() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;

        let result = handle_skill_command("list", &mut agent).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_skill_command_no_args() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;

        // Empty command should show help
        let result = handle_skill_command("", &mut agent).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_mcp_command_list() {
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result = handle_mcp_command(&["list"], &mcp_manager).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_mcp_command_tools() {
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        let result = handle_mcp_command(&["tools"], &mcp_manager).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_mcp_command_no_args() {
        let mcp_manager = Arc::new(crate::mcp::McpManager::new());

        // Empty command should show help
        let result = handle_mcp_command(&[], &mcp_manager).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_permissions_command_no_args() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;

        // No args should display current permissions
        let result = handle_permissions_command(&[], &mut agent).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_file_permissions_command_no_args() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;

        // No args should display current file permissions
        let result = handle_file_permissions_command(&[], &mut agent).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_search_command_no_args() {
        let config = crate::config::Config::default();
        let mut agent =
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await;

        // No args should show help
        let result = handle_search_command(&mut agent, "", None).await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_format_resume_option_with_subagent() {
        let conversation = crate::database::Conversation {
            id: "test-id-2".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            system_prompt: Some("Custom prompt".to_string()),
            model: "gpt-4".to_string(),
            subagent: Some("test-subagent".to_string()),
            total_tokens: 500,
            request_count: 10,
        };
        let preview = "Another preview";
        let result = format_resume_option(&conversation, preview);

        // Should contain date and preview, single line
        assert!(result.contains("Another preview"));
        assert!(result.contains(" · ")); // separator
        assert!(!result.contains('\n')); // single line
    }

    #[test]
    fn test_truncate_line_with_newlines() {
        let line = "Line with\nnewline character";
        let result = truncate_line(line, 50);
        assert_eq!(result, "Line with\nnewline character");
    }

    #[test]
    fn test_truncate_line_boundary_condition() {
        let line = "12345678901234567890123456789012345678901234567890X"; // 51 chars
        let result = truncate_line(line, 50);
        assert_eq!(result.len(), 53); // 50 + "..."
        assert!(result.ends_with("..."));
    }

    #[test]
    fn test_build_message_preview_whitespace_only() {
        let messages = vec![
            crate::database::Message {
                id: "msg-1".to_string(),
                role: "user".to_string(),
                content: "   \n\n   ".to_string(),
                created_at: chrono::Utc::now(),
            },
            crate::database::Message {
                id: "msg-2".to_string(),
                role: "assistant".to_string(),
                content: "Actual content".to_string(),
                created_at: chrono::Utc::now(),
            },
        ];
        let result = build_message_preview(&messages);
        assert!(result.contains("Actual content"));
    }

    #[test]
    fn test_build_message_preview_multiline() {
        let messages = vec![crate::database::Message {
            id: "msg-1".to_string(),
            role: "user".to_string(),
            content: "First line\nSecond line\nThird line".to_string(),
            created_at: chrono::Utc::now(),
        }];
        let result = build_message_preview(&messages);
        // Should only show first line
        assert!(result.contains("First line"));
        assert!(!result.contains("Second line"));
    }

    #[test]
    fn test_create_spinner() {
        let spinner = create_spinner();
        assert!(!spinner.is_finished());
    }

    #[test]
    fn test_print_usage_stats() {
        let config = crate::config::Config::default();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let agent = rt.block_on(async {
            crate::agent::Agent::new_with_plan_mode(config, "test-model".to_string(), false, false)
                .await
        });
        // Should not panic
        print_usage_stats(&agent);
    }

    #[test]
    fn test_truncate_line_special_characters() {
        let line = "Special: @#$%^&*()!";
        let result = truncate_line(line, 50);
        assert_eq!(result, "Special: @#$%^&*()!");
    }

    #[test]
    fn test_truncate_line_mixed_unicode_ascii() {
        let line = "Mix: Hello 世界 World!";
        let result = truncate_line(line, 50);
        assert!(result.len() <= 50 || result.ends_with("..."));
    }

    #[test]
    #[serial_test::serial]
    fn handle_hooks_command_lists_available_events() {
        let out = crate::tests_support::capture_stdout(|| {
            handle_hooks_command(&["events"]).unwrap();
        });

        for event in [
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "Stop",
            "SubagentStop",
            "SessionStart",
            "PermissionRequest",
        ] {
            assert!(out.contains(event), "events output missing {}: {}", event, out);
        }
    }

    #[test]
    #[serial_test::serial]
    fn handle_hooks_command_shows_config_paths() {
        let out = crate::tests_support::capture_stdout(|| {
            handle_hooks_command(&["paths"]).unwrap();
        });

        assert!(out.contains("hooks.json"), "output: {}", out);
        assert!(out.contains("Global") && out.contains("Project"), "output: {}", out);
    }

    #[test]
    #[serial_test::serial]
    fn handle_hooks_command_rejects_unknown_subcommand() {
        let out = crate::tests_support::capture_stdout(|| {
            handle_hooks_command(&["bogus"]).unwrap();
        });

        assert!(out.contains("Unknown hooks command: bogus"), "output: {}", out);
    }

    #[test]
    #[serial_test::serial]
    fn handle_hooks_command_help_renders() {
        let out = crate::tests_support::capture_stdout(|| {
            handle_hooks_command(&["help"]).unwrap();
        });
        assert!(!out.is_empty());
    }
}

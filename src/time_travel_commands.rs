//! `/timeline`, `/rewind` and `/replay`: time travel from the terminal.

use crate::agent::Agent;
use crate::trace::{
    self, decode_message, has_untracked_side_effects, tool_calls_in, ForkMode, ForkRequest,
    RestoreOp,
};
use anyhow::{anyhow, Result};
use colored::*;

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        format!("{}…", flat.chars().take(max).collect::<String>())
    } else {
        flat
    }
}

fn text_of(message: &crate::anthropic::Message) -> String {
    message
        .content
        .iter()
        .filter(|b| b.block_type == "text")
        .filter_map(|b| b.text.as_deref())
        .collect::<Vec<_>>()
        .join(" ")
}

fn tokens(n: i64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

pub fn print_timeline_help() {
    app_println!("{}", "Time travel".cyan().bold());
    app_println!(
        "  /timeline                 List the recorded steps (model requests) of this conversation"
    );
    app_println!("  /timeline <step>          Show exactly what the model saw and did at a step");
    app_println!(
        "  /rewind <step> [flags]    Fork the conversation at a step and switch to the fork"
    );
    app_println!("      --files               Also restore files to their state before that step");
    app_println!(
        "      --force               Restore even files changed outside this conversation"
    );
    app_println!(
        "      --response            Keep the step's response; /replay then re-runs its tool calls"
    );
    app_println!(
        "      --retype              Drop the turn's user message so you can type a new one"
    );
    app_println!("      --model <name>        Use a different model in the fork");
    app_println!("  /replay                   Continue the conversation from where it stands, without a new message");
    app_println!("  The web UI (--web) has a full timeline with scrubbing, editing and diffs.");
}

/// Handles `/timeline [step]`.
pub async fn handle_timeline_command(agent: &Agent, args: &[&str]) -> Result<()> {
    let db = agent
        .database_manager()
        .ok_or_else(|| anyhow!("Time travel needs the database; it is not configured."))?;
    let conversation_id = agent
        .current_conversation_id()
        .ok_or_else(|| anyhow!("No active conversation."))?;

    if let Some(arg) = args.first() {
        if *arg == "help" {
            print_timeline_help();
            return Ok(());
        }
        let index: i64 = arg
            .parse()
            .map_err(|_| anyhow!("Expected a step number, got '{}'", arg))?;
        return show_step(&db, &conversation_id, index).await;
    }

    let steps = db.trace_list_steps(&conversation_id).await?;
    let changes = db.trace_file_changes(&conversation_id).await?;
    let forks = db.conversation_forks(&conversation_id).await?;

    app_println!();
    let mut header = format!("⏱  Timeline · conversation {}", short(&conversation_id));
    if let Some(lineage) = db.conversation_lineage(&conversation_id).await? {
        header.push_str(&format!(
            " (forked from {} at step {})",
            short(&lineage.parent_conversation_id),
            lineage.forked_from_step
        ));
    }
    app_println!("{}", header.cyan().bold());
    if steps.is_empty() {
        app_println!(
            "  {}",
            "No steps recorded yet. Each request to the model becomes a step.".dimmed()
        );
        if !trace::tracing_enabled() {
            app_println!("  {}", "Tracing is off (FLEXORAMA_TRACE=0).".yellow());
        }
        return Ok(());
    }

    let mut turn = 0;
    let mut last_turn_id = String::new();
    for step in &steps {
        if step.turn_id != last_turn_id {
            turn += 1;
            last_turn_id = step.turn_id.clone();
            let opening = match step.message_hashes.last() {
                Some(h) => db.get_blob(h).await?.and_then(|b| decode_message(&b).ok()),
                None => None,
            };
            let label = opening
                .filter(|m| m.role == "user")
                .map(|m| one_line(&text_of(&m), 70))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "(continued)".to_string());
            app_println!(
                "  {} {}",
                format!("Turn {}", turn).bold(),
                format!("“{}”", label).dimmed()
            );
        }

        let response = match &step.response_hash {
            Some(h) => db.get_blob(h).await?.and_then(|b| decode_message(&b).ok()),
            None => None,
        };
        let calls = response.as_ref().map(tool_calls_in).unwrap_or_default();
        let mut detail = if let Some(err) = &step.error {
            format!("error: {}", one_line(err, 50)).red().to_string()
        } else if calls.is_empty() {
            let text = response.as_ref().map(text_of).unwrap_or_default();
            format!("reply “{}”", one_line(&text, 50))
        } else {
            let names: Vec<&str> = calls.iter().map(|c| c.name.as_str()).collect();
            format!("→ {}", names.join(", "))
        };
        let files = changes
            .iter()
            .filter(|c| c.step_id.as_deref() == Some(&step.id))
            .count();
        if files > 0 {
            detail.push_str(&format!(
                "  ✎ {} file{}",
                files,
                if files == 1 { "" } else { "s" }
            ));
        }
        if calls.iter().any(|c| has_untracked_side_effects(&c.name)) {
            detail.push_str(&"  ⚠ shell".yellow().to_string());
        }
        let fork_count = forks
            .iter()
            .filter(|f| f.forked_from_step_id.as_deref() == Some(&step.id))
            .count();
        if fork_count > 0 {
            detail.push_str(&format!("  ⑂ {}", fork_count).magenta().to_string());
        }
        app_println!(
            "    {} {:<22} {:>6}→{:<6} {:>6}  {}",
            format!("#{:<3}", step.step_index).yellow(),
            one_line(&step.model, 22),
            tokens(step.input_tokens),
            tokens(step.output_tokens),
            format!("{:.1}s", step.duration_ms as f64 / 1000.0),
            detail
        );
    }
    app_println!();
    app_println!(
        "  {}",
        "/timeline <step> for details · /rewind <step> [--files] to fork · /timeline help".dimmed()
    );
    Ok(())
}

async fn show_step(
    db: &crate::database::DatabaseManager,
    conversation_id: &str,
    index: i64,
) -> Result<()> {
    let step = db
        .trace_get_step_by_index(conversation_id, index)
        .await?
        .ok_or_else(|| anyhow!("No step #{} in this conversation.", index))?;
    let messages = db.load_messages(&step.message_hashes).await?;

    app_println!();
    app_println!(
        "{}",
        format!(
            "Step #{} · {} · {}",
            step.step_index,
            step.model,
            step.created_at.format("%Y-%m-%d %H:%M:%S")
        )
        .cyan()
        .bold()
    );
    app_println!(
        "  provider {} · max_tokens {} · temperature {} · effort {} · {} in / {} out · {} ms",
        step.provider,
        step.max_tokens,
        step.temperature,
        step.effort,
        step.input_tokens,
        step.output_tokens,
        step.duration_ms
    );
    if let Some(h) = &step.system_prompt_hash {
        let prompt = db.get_blob(h).await?.unwrap_or_default();
        app_println!(
            "  {} ({} chars) {}",
            "System prompt".bold(),
            prompt.len(),
            one_line(&prompt, 80).dimmed()
        );
    }
    app_println!("  {} {} messages", "Input:".bold(), messages.len());
    let start = messages.len().saturating_sub(6);
    if start > 0 {
        app_println!("    {}", format!("… {} earlier messages", start).dimmed());
    }
    for (i, message) in messages.iter().enumerate().skip(start) {
        for block in &message.content {
            let body = match block.block_type.as_str() {
                "text" => one_line(block.text.as_deref().unwrap_or(""), 90),
                "tool_use" => format!(
                    "{}({})",
                    block.name.as_deref().unwrap_or("?"),
                    one_line(
                        &block
                            .input
                            .as_ref()
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                        70
                    )
                ),
                "tool_result" => format!(
                    "{}{}",
                    if block.is_error == Some(true) {
                        "error: "
                    } else {
                        ""
                    },
                    one_line(block.content.as_deref().unwrap_or(""), 80)
                ),
                other => format!("[{}]", other),
            };
            app_println!(
                "    [{}] {:<9} {:<11} {}",
                i,
                message.role,
                block.block_type,
                body
            );
        }
    }
    match &step.response_hash {
        Some(h) => {
            let response = decode_message(&db.get_blob(h).await?.unwrap_or_default())?;
            app_println!("  {}", "Response:".bold());
            for block in &response.content {
                let body = match block.block_type.as_str() {
                    "tool_use" => format!(
                        "{}({})",
                        block.name.as_deref().unwrap_or("?"),
                        one_line(
                            &block
                                .input
                                .as_ref()
                                .map(|v| v.to_string())
                                .unwrap_or_default(),
                            70
                        )
                    ),
                    _ => one_line(block.text.as_deref().unwrap_or(""), 100),
                };
                app_println!("    {:<11} {}", block.block_type, body);
            }
        }
        None => app_println!(
            "  {} {}",
            "Response:".bold(),
            step.error.as_deref().unwrap_or("(none recorded)").red()
        ),
    }
    let changes: Vec<_> = db
        .trace_file_changes(conversation_id)
        .await?
        .into_iter()
        .filter(|c| c.step_id.as_deref() == Some(&step.id))
        .collect();
    if !changes.is_empty() {
        app_println!("  {}", "Files changed:".bold());
        for c in changes {
            app_println!(
                "    {:<10} {:?} → {:?}  {}",
                c.tool_name,
                c.before_kind,
                c.after_kind,
                c.path
            );
        }
    }
    Ok(())
}

/// Handles `/rewind <step> [--files] [--force] [--response] [--retype] [--model m]`.
pub async fn handle_rewind_command(agent: &mut Agent, args: &[&str]) -> Result<()> {
    let db = agent
        .database_manager()
        .ok_or_else(|| anyhow!("Time travel needs the database; it is not configured."))?;
    let conversation_id = agent
        .current_conversation_id()
        .ok_or_else(|| anyhow!("No active conversation."))?;

    let mut index: Option<i64> = None;
    let mut restore = false;
    let mut force = false;
    let mut retype = false;
    let mut request = ForkRequest::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match *arg {
            "--files" => restore = true,
            "--force" => force = true,
            "--response" => request.mode = ForkMode::Response,
            "--retype" => retype = true,
            "--model" => {
                request.model = Some(
                    iter.next()
                        .ok_or_else(|| anyhow!("--model needs a model name"))?
                        .to_string(),
                )
            }
            "" => {}
            other => {
                index = Some(other.parse().map_err(|_| {
                    anyhow!("Unknown argument '{}'. Usage: /rewind <step> [--files] [--force] [--response] [--retype] [--model m]", other)
                })?)
            }
        }
    }
    let index =
        index.ok_or_else(|| anyhow!("Usage: /rewind <step>  (see /timeline for step numbers)"))?;
    let step = db
        .trace_get_step_by_index(&conversation_id, index)
        .await?
        .ok_or_else(|| anyhow!("No step #{} in this conversation.", index))?;

    if retype {
        if request.mode == ForkMode::Response {
            return Err(anyhow!("--retype and --response cannot be combined"));
        }
        let messages = db.load_messages(&step.message_hashes).await?;
        let cut = messages
            .iter()
            .rposition(|m| m.role == "user" && m.content.iter().any(|b| b.block_type == "text"))
            .ok_or_else(|| anyhow!("Step #{} has no user message to retype", index))?;
        if cut == 0 {
            return Err(anyhow!(
                "That is the first message; start a new conversation instead (/clear)."
            ));
        }
        request.truncate_to = Some(cut);
    }

    if restore {
        let plan = trace::plan_restore(&db, &conversation_id, step.step_index).await?;
        let pending: Vec<_> = plan
            .iter()
            .filter(|a| a.op != RestoreOp::Unchanged)
            .collect();
        if pending.is_empty() {
            app_println!(
                "{}",
                "Files already match their state before this step.".dimmed()
            );
        }
        let conflicts: Vec<_> = plan.iter().filter(|a| a.conflict).collect();
        if !conflicts.is_empty() && !force {
            app_eprintln!(
                "{} These files changed outside this conversation since the agent last touched them:",
                "⚠".yellow()
            );
            for c in conflicts {
                app_eprintln!("    {}", c.path);
            }
            return Err(anyhow!(
                "Nothing was changed. Re-run with --force to overwrite them."
            ));
        }
    }

    let (fork_id, outcomes) = agent
        .fork_from_step(&step.id, &request, restore, force)
        .await?;
    for outcome in &outcomes {
        if outcome.op == RestoreOp::Unchanged {
            continue;
        }
        if outcome.ok {
            app_println!("  {} {:?} {}", "↺".green(), outcome.op, outcome.path);
        } else {
            app_eprintln!(
                "  {} {:?} {}: {}",
                "✗".red(),
                outcome.op,
                outcome.path,
                outcome.message.as_deref().unwrap_or("failed")
            );
        }
    }

    app_println!(
        "{} Rewound to step #{} — now in fork {} (the original conversation is untouched).",
        "⏪".green(),
        index,
        short(&fork_id)
    );
    let next = if retype {
        "Type the message you want to send instead."
    } else if request.mode == ForkMode::Response {
        "Use /replay to re-run the step's tool calls and continue, or type a new message."
    } else {
        "Use /replay to ask the model again from here, or type a new message."
    };
    app_println!("   {}", next.dimmed());
    if !restore
        && db
            .trace_file_changes(&conversation_id)
            .await?
            .iter()
            .any(|c| c.step_index.map(|i| i >= index).unwrap_or(false))
    {
        app_println!(
            "   {}",
            "Files the agent changed after this step were left as they are (add --files to restore them).".dimmed()
        );
    }
    Ok(())
}

use std::io::Write;

use anyhow::{Result, anyhow, bail, Context};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};

use crate::config::Config;
use crate::llm::client::Client;
use crate::llm::types::{Message, ToolCall};
use crate::session::Session;
use crate::subagent;
use crate::tools;

type LineReader = Lines<BufReader<tokio::io::Stdin>>;

/// Terminal dialogue loop: read user input, stream the assistant's answer,
/// execute its tool calls until the assistant produces a plain answer.
pub async fn run(client: &Client, config: &Config, session: &mut Session) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let tool_defs = tools::tool_defs();

    loop {
        print!("> ");
        std::io::stdout().flush()?;

        let Some(line) = lines.next_line().await? else {
            println!();
            break;
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if matches!(input, "/quit" | "/exit") {
            break;
        }

        session.push(Message::User {
            content: input.to_string(),
        });

        // Agentic loop: the model may call tools until it produces a plain
        // answer.
        loop {
            let reply = match client
                .stream_chat(&config.model, session.messages(), Some(&tool_defs), |text| {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                })
                .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    eprintln!("error: {error:#}");
                    break;
                }
            };

            let tool_calls = match &reply {
                Message::Assistant { tool_calls, .. } => tool_calls.clone().unwrap_or_default(),
                _ => Vec::new(),
            };
            session.push(reply);

            if tool_calls.is_empty() {
                println!();
                break;
            }

            println!();
            for call in &tool_calls {
                println!(
                    "[tool call] {}({})",
                    call.function.name, call.function.arguments
                );
                let result =
                    dispatch_tool_call(client, config, session.messages(), &mut lines, call).await;
                session.push(Message::Tool {
                    tool_call_id: call.id.clone(),
                    content: result,
                });
            }
        }
    }

    Ok(())
}

/// Executes one tool call and returns the tool-result content.
async fn dispatch_tool_call(
    client: &Client,
    config: &Config,
    history: &[Message],
    lines: &mut LineReader,
    call: &ToolCall,
) -> String {
    match dispatch_tool(client, config, history, lines, call).await {
        Ok(result) => result,
        Err(error) => format!("error: {error:#}"),
    }
}

async fn dispatch_tool(
    client: &Client,
    config: &Config,
    history: &[Message],
    lines: &mut LineReader,
    call: &ToolCall,
) -> Result<String> {
    let args: serde_json::Value = serde_json::from_str(&call.function.arguments)
        .context("invalid tool arguments JSON")?;
    match call.function.name.as_str() {
        "read_file" => Ok(tools::read_file(tools::arg_str(&args, "path")?)?),
        "write_file" => Ok(tools::write_file(
            tools::arg_str(&args, "path")?,
            tools::arg_str(&args, "content")?,
        )?),
        "run_command" => {
            let command = tools::arg_str(&args, "command")?;
            run_command_with_safety_check(client, config, history, lines, command).await
        }
        other => bail!("unknown tool {other:?}"),
    }
}

/// Runs a command after the safety check subagent verdict (MVP item 3):
/// not suspicious — run automatically; suspicious — show the subagent's
/// descriptions (command + each subcommand) and ask the user.
async fn run_command_with_safety_check(
    client: &Client,
    config: &Config,
    history: &[Message],
    lines: &mut LineReader,
    command: &str,
) -> Result<String> {
    println!("[safety check] {command}");
    let verdict = subagent::check_command(client, &config.safety_model, history, command)
        .await
        .map_err(|error| {
            anyhow!(
                "command safety check failed ({error:#}); the command was NOT executed"
            )
        })?;

    if verdict.suspicious {
        println!("[!] suspicious command: {}", verdict.description);
        for sub in &verdict.subcommands {
            println!("    - {}: {}", sub.command, sub.description);
        }
        if !verdict.reason.is_empty() {
            println!("    reason: {}", verdict.reason);
        }
        println!("    command: {command}");

        print!("    run it? [y/N] ");
        let _ = std::io::stdout().flush();
        // EOF at the prompt yields an empty answer — a refusal.
        let answer = lines
            .next_line()
            .await
            .context("failed to read the user's answer")?
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if !matches!(answer.as_str(), "y" | "yes") {
            return Ok(
                "user rejected the command; do NOT run it; adjust your approach or ask the user"
                    .to_string(),
            );
        }
    }

    tools::run_command(command).await
}
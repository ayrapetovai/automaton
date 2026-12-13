use std::io::Write;

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::llm::client::Client;
use crate::llm::types::Message;
use crate::session::Session;

/// Placeholder tool result for stage 1; real tools arrive in stage 2.
const TOOL_STUB: &str = "tool execution is not implemented at this stage";

/// Terminal dialogue loop: read user input, stream the assistant's answer,
/// keep going until the assistant stops calling tools.
pub async fn run(client: &Client, session: &mut Session) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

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
        // answer. At stage 1 every tool call receives the same stub result,
        // which keeps the chat protocol valid.
        loop {
            let reply = match client
                .stream_chat(session.messages(), |text| {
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
                session.push(Message::Tool {
                    tool_call_id: call.id.clone(),
                    content: TOOL_STUB.to_string(),
                });
            }
        }
    }

    Ok(())
}
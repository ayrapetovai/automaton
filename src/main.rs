mod analyst;
mod catalog;
mod compaction;
mod config;
mod editor;
mod fsm;
mod gate;
mod input;
mod install;
mod journal;
mod llm;
mod markdown;
mod mcp;
mod session;
mod strategy;
mod subagent;
mod tactic;
mod tools;
mod ui;

use anyhow::Result;
use clap::Parser;

use config::{Cli, Command, Config};
use llm::client::Client;
use session::Session;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Command::Install { source }) = cli.command {
        return install::run(&source).await;
    }

    let config = Config::from_cli(cli)?;
    if config.api_key.is_empty() {
        println!("note: no API key — requests will be unauthenticated");
    }
    let client = Client::new(config.base_url.clone(), config.api_key.clone())?;

    println!("automaton — type a message, /quit to exit");
    let mut session = Session::new();
    ui::run(&client, &config, &mut session).await
}
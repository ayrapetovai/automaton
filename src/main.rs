mod analyst;
mod catalog;
mod compaction;
mod config;
mod fsm;
mod gate;
mod journal;
mod llm;
mod session;
mod strategy;
mod subagent;
mod tactic;
mod tools;
mod ui;

use anyhow::Result;
use clap::Parser;

use config::{Cli, Config};
use llm::client::Client;
use session::Session;

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_cli(Cli::parse())?;
    let client = Client::new(config.base_url.clone(), config.api_key.clone())?;

    println!("automaton — type a message, /quit to exit");
    let mut session = Session::new();
    ui::run(&client, &config, &mut session).await
}
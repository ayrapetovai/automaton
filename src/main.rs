mod config;
mod llm;
mod session;
mod ui;

use anyhow::Result;
use clap::Parser;

use config::Cli;
use llm::client::Client;
use session::Session;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let api_key = cli.api_key()?;
    let client = Client::new(cli.base_url, cli.model, api_key)?;

    println!("automaton — type a message, /quit to exit");
    let mut session = Session::new();
    ui::run(&client, &mut session).await
}
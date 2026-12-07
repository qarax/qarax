use std::io::{self, Write};

use anyhow::Context;
use clap::Args;

use crate::config;

#[derive(Args)]
pub struct ConfigureArgs {
    /// Server URL to save (skips interactive prompt)
    #[arg(long)]
    server: Option<String>,

    /// API token to save (skips interactive prompt)
    #[arg(long)]
    token: Option<String>,
}

pub fn run(args: ConfigureArgs) -> anyhow::Result<()> {
    let path = config::path().context("no config directory: is HOME set?")?;
    let mut cfg = config::load_from(&path)?;

    let server = match args.server {
        Some(server) => server,
        None => {
            let current = cfg
                .server
                .unwrap_or_else(|| crate::DEFAULT_SERVER.to_string());
            prompt(&format!("Server URL [{current}]: "))?.unwrap_or(current)
        }
    };
    let token = match args.token {
        Some(token) => Some(token),
        None => {
            let question = match cfg.token {
                Some(_) => "API token [unchanged, leave blank to keep]: ",
                None => "API token [none, leave blank to skip]: ",
            };
            prompt(question)?.or(cfg.token)
        }
    };

    cfg.server = Some(server.clone());
    cfg.token = token;
    config::save_to(&path, &cfg)?;

    println!("Saved to {}", path.display());
    println!("  server = {server}");
    let token = match cfg.token {
        Some(_) => "<set>",
        None => "<none>",
    };
    println!("  token = {token}");
    Ok(())
}

/// What the user answers to `question`; none for a blank line.
fn prompt(question: &str) -> anyhow::Result<Option<String>> {
    print!("{question}");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let input = input.trim();
    Ok((!input.is_empty()).then(|| input.to_string()))
}

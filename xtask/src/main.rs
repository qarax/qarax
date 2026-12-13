mod changed;
mod checks;
mod cmd;
mod manifest;
mod verify;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "xtask",
    about = "Unified local and CI verification entrypoint for qarax"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run verification checks for a tier (`fast`, `integration`, or `kvm`).
    Verify(verify::VerifyArgs),
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Verify(args) => verify::execute(args),
    }
}

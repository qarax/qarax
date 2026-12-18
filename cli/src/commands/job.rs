use clap::{Args, Subcommand};
use qarax_api::jobs::Job;
use uuid::Uuid;

use crate::{
    client::{Call, Client},
    output::{OutputFormat, emit},
};

#[derive(Args)]
pub struct JobArgs {
    #[command(subcommand)]
    command: JobCommand,
}

#[derive(Subcommand)]
enum JobCommand {
    /// Get details of an async job
    Get {
        /// Job ID
        id: Uuid,
    },
}

pub async fn run(args: JobArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    match args.command {
        JobCommand::Get { id } => emit(
            &client.get(&format!("/jobs/{id}")).fetch::<Job>().await?,
            output,
        ),
    }
}

use clap::{Args, Subcommand};
use qarax_api::audit_log::{AuditAction, AuditLog, AuditResourceType};
use uuid::Uuid;

use crate::{
    client::{Call, Client},
    output::{OutputFormat, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct AuditLogArgs {
    #[command(subcommand)]
    command: AuditLogCommand,
}

#[derive(Subcommand)]
enum AuditLogCommand {
    /// List audit log entries, newest first
    List {
        /// Filter by resource type
        #[arg(long, value_enum)]
        resource_type: Option<AuditResourceType>,
        /// Filter by resource ID
        #[arg(long)]
        resource_id: Option<Uuid>,
        /// Filter by action
        #[arg(long, value_enum)]
        action: Option<AuditAction>,
        /// The most entries to list
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Get a single audit log entry by ID
    Get {
        /// Audit log entry ID
        id: Uuid,
    },
}

row!(AuditLog, |entry| {
    "Time": entry.created_at,
    "Action": entry.action,
    "Type": entry.resource_type,
    "Resource": entry.resource_id,
    "Name": or_dash(entry.resource_name.as_ref()),
});

pub async fn run(args: AuditLogArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    match args.command {
        AuditLogCommand::List {
            resource_type,
            resource_id,
            action,
            limit,
        } => {
            let query = [
                ("resource_type", resource_type.map(|kind| kind.to_string())),
                ("resource_id", resource_id.map(|id| id.to_string())),
                ("action", action.map(|action| action.to_string())),
            ];
            let entries: Vec<AuditLog> = client.list("/audit-logs", &query, limit).await?;
            emit_list(&entries, output)
        }
        AuditLogCommand::Get { id } => emit(
            &client
                .get(&format!("/audit-logs/{id}"))
                .fetch::<AuditLog>()
                .await?,
            output,
        ),
    }
}

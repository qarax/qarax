use clap::{Args, Subcommand};
use qarax_api::lifecycle_hooks::{
    HookExecution, HookScope, LifecycleHook, NewLifecycleHook, UpdateLifecycleHook,
};

use super::Change;
use crate::{
    client::{Call, Client, NO_QUERY, create, delete, get, list, resolve},
    output::{OutputFormat, created, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct HookArgs {
    #[command(subcommand)]
    command: HookCommand,
}

#[derive(Subcommand)]
enum HookCommand {
    /// List all lifecycle hooks
    List,
    /// Get details of a lifecycle hook
    Get {
        /// Hook name or ID
        hook: String,
    },
    /// Create a new lifecycle hook
    Create {
        /// Hook name
        #[arg(long)]
        name: String,
        /// Webhook URL to POST events to
        #[arg(long)]
        url: String,
        /// Hook scope
        #[arg(long, value_enum, default_value = "global")]
        scope: HookScope,
        /// Scope value (VM ID for vm scope, tag name for tag scope)
        #[arg(long)]
        scope_value: Option<String>,
        /// Comma-separated list of events to trigger on (none: all)
        #[arg(long, value_delimiter = ',')]
        events: Vec<String>,
        /// HMAC secret for payload signing
        #[arg(long)]
        secret: Option<String>,
    },
    /// Update a lifecycle hook
    Update {
        /// Hook name or ID
        hook: String,
        /// New webhook URL
        #[arg(long)]
        url: Option<String>,
        /// Enable or disable the hook
        #[arg(long)]
        active: Option<bool>,
        /// New scope
        #[arg(long, value_enum)]
        scope: Option<HookScope>,
        /// New scope value
        #[arg(long)]
        scope_value: Option<String>,
        /// Clear the scope value
        #[arg(long, conflicts_with = "scope_value")]
        clear_scope_value: bool,
        /// New comma-separated events list
        #[arg(long, value_delimiter = ',')]
        events: Option<Vec<String>>,
        /// New HMAC secret
        #[arg(long)]
        secret: Option<String>,
        /// Clear the HMAC secret
        #[arg(long, conflicts_with = "secret")]
        clear_secret: bool,
    },
    /// Delete a lifecycle hook
    Delete {
        /// Hook name or ID
        hook: String,
    },
    /// List executions of a lifecycle hook
    Executions {
        /// Hook name or ID
        hook: String,
    },
}

row!(LifecycleHook, |hook| {
    "ID": hook.id,
    "Name": hook.name,
    "URL": hook.url,
    "Scope": match &hook.scope_value {
        Some(value) => format!("{}:{value}", hook.scope),
        None => hook.scope.to_string(),
    },
    "Events": match hook.events.is_empty() {
        true => "*".to_string(),
        false => hook.events.join(","),
    },
    "Active": hook.active,
});

row!(HookExecution, |execution| {
    "ID": execution.id,
    "VM": execution.vm_id,
    "Transition": format!("{} -> {}", execution.previous_status, execution.new_status),
    "Status": execution.status,
    "Attempts": format!("{}/{}", execution.attempt_count, execution.max_attempts),
    "Response": or_dash(execution.response_status),
    "Created": execution.created_at,
});

pub async fn run(args: HookArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    let hook_id = |hook: String| async move { resolve::<LifecycleHook>(client, &hook).await };
    match args.command {
        HookCommand::List => emit_list(&list::<LifecycleHook>(client, &NO_QUERY).await?, output),
        HookCommand::Get { hook } => emit(
            &get::<LifecycleHook>(client, hook_id(hook).await?).await?,
            output,
        ),
        HookCommand::Create {
            name,
            url,
            scope,
            scope_value,
            events,
            secret,
        } => {
            let new = NewLifecycleHook {
                name,
                url,
                secret,
                scope,
                scope_value,
                events,
            };
            created("hook", create::<LifecycleHook>(client, &new).await?, output)
        }
        HookCommand::Update {
            hook,
            url,
            active,
            scope,
            scope_value,
            clear_scope_value,
            events,
            secret,
            clear_secret,
        } => {
            let id = hook_id(hook).await?;
            let update = UpdateLifecycleHook {
                url,
                secret: Change::from_flags(secret, clear_secret).patch(),
                scope,
                scope_value: Change::from_flags(scope_value, clear_scope_value).patch(),
                events,
                active,
            };
            let hook: LifecycleHook = client
                .patch(&format!("/hooks/{id}"))
                .json(&update)
                .fetch()
                .await?;
            emit(&hook, output)
        }
        HookCommand::Delete { hook } => {
            let id = hook_id(hook).await?;
            delete::<LifecycleHook>(client, id).await?;
            println!("Deleted hook: {id}");
            Ok(())
        }
        HookCommand::Executions { hook } => {
            let id = hook_id(hook).await?;
            let executions: Vec<HookExecution> = client
                .list(&format!("/hooks/{id}/executions"), &NO_QUERY, usize::MAX)
                .await?;
            emit_list(&executions, output)
        }
    }
}

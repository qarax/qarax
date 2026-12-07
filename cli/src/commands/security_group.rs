use clap::{Args, Subcommand};
use qarax_api::security_groups::{
    NewSecurityGroup, NewSecurityGroupRule, SecurityGroup, SecurityGroupDirection,
    SecurityGroupProtocol, SecurityGroupRule,
};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    client::{Call, Client, NO_QUERY, create, delete, get, list, resolve},
    output::{OutputFormat, created, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct SecurityGroupArgs {
    #[command(subcommand)]
    command: SecurityGroupCommand,
}

#[derive(Subcommand)]
enum SecurityGroupCommand {
    /// List security groups
    List,
    /// Get a security group, with its rules
    Get {
        /// Security group name or ID
        security_group: String,
    },
    /// Create a security group
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a security group
    Delete {
        /// Security group name or ID
        security_group: String,
    },
    /// List rules in a security group
    ListRules {
        /// Security group name or ID
        security_group: String,
    },
    /// Add a rule to a security group
    AddRule {
        /// Security group name or ID
        #[arg(long)]
        security_group: String,
        #[arg(long, value_enum)]
        direction: SecurityGroupDirection,
        #[arg(long, value_enum)]
        protocol: SecurityGroupProtocol,
        #[arg(long)]
        cidr: Option<String>,
        #[arg(long)]
        port_start: Option<i32>,
        #[arg(long)]
        port_end: Option<i32>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a rule from a security group
    DeleteRule {
        /// Security group name or ID
        #[arg(long)]
        security_group: String,
        /// Rule ID
        #[arg(long)]
        rule_id: Uuid,
    },
}

/// A security group with its rules, as `security-group get` shows it.
#[derive(Serialize)]
struct GroupDetail {
    #[serde(flatten)]
    group: SecurityGroup,
    rules: Vec<SecurityGroupRule>,
}

row!(SecurityGroup, |group| {
    "ID": group.id,
    "Name": group.name,
    "Description": or_dash(group.description.as_ref()),
});

row!(SecurityGroupRule, |rule| {
    "ID": rule.id,
    "Direction": rule.direction,
    "Protocol": rule.protocol,
    "CIDR": or_dash(rule.cidr.as_ref()),
    "Ports": match (rule.port_start, rule.port_end) {
        (Some(start), Some(end)) if start != end => format!("{start}-{end}"),
        (Some(port), _) | (None, Some(port)) => port.to_string(),
        (None, None) => "-".to_string(),
    },
    "Description": or_dash(rule.description.as_ref()),
});

pub async fn run(
    args: SecurityGroupArgs,
    client: &Client,
    output: OutputFormat,
) -> anyhow::Result<()> {
    let group_id = |group: String| async move { resolve::<SecurityGroup>(client, &group).await };
    let rules = |id: Uuid| client.get(&format!("/security-groups/{id}/rules"));
    match args.command {
        SecurityGroupCommand::List => {
            emit_list(&list::<SecurityGroup>(client, &NO_QUERY).await?, output)
        }
        SecurityGroupCommand::Get { security_group } => {
            let id = group_id(security_group).await?;
            let detail = GroupDetail {
                group: get(client, id).await?,
                rules: rules(id).fetch().await?,
            };
            emit(&detail, output)
        }
        SecurityGroupCommand::Create { name, description } => {
            let new = NewSecurityGroup { name, description };
            created(
                "security group",
                create::<SecurityGroup>(client, &new).await?,
                output,
            )
        }
        SecurityGroupCommand::Delete { security_group } => {
            let id = group_id(security_group).await?;
            delete::<SecurityGroup>(client, id).await?;
            println!("Deleted security group: {id}");
            Ok(())
        }
        SecurityGroupCommand::ListRules { security_group } => {
            let id = group_id(security_group).await?;
            emit_list(&rules(id).fetch::<Vec<SecurityGroupRule>>().await?, output)
        }
        SecurityGroupCommand::AddRule {
            security_group,
            direction,
            protocol,
            cidr,
            port_start,
            port_end,
            description,
        } => {
            let id = group_id(security_group).await?;
            let rule = NewSecurityGroupRule {
                direction,
                protocol,
                cidr,
                port_start,
                port_end,
                description,
            };
            let rule: SecurityGroupRule = client
                .post(&format!("/security-groups/{id}/rules"))
                .json(&rule)
                .fetch()
                .await?;
            created("security group rule", rule.id, output)
        }
        SecurityGroupCommand::DeleteRule {
            security_group,
            rule_id,
        } => {
            let id = group_id(security_group).await?;
            client
                .delete(&format!("/security-groups/{id}/rules/{rule_id}"))
                .call()
                .await?;
            println!("Deleted security group rule: {rule_id}");
            Ok(())
        }
    }
}

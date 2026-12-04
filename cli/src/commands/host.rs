use std::collections::BTreeMap;

use clap::{Args, Subcommand};
use tabled::{Table, Tabled, settings::Style};

use crate::{
    api::{
        self,
        models::{DeployHostRequest, NewHost, UpdateHostPlacementRequest, UpdateHostRequest},
    },
    client::Client,
};

use super::{OutputFormat, format_bytes, parse_key_value_pairs, print_output, resolve_host_id};

#[derive(Args)]
pub struct HostArgs {
    #[command(subcommand)]
    command: HostCommand,
}

#[derive(Subcommand)]
enum HostCommand {
    /// List all hosts
    List {
        /// Filter by architecture (e.g. x86_64, aarch64, riscv64)
        #[arg(long)]
        architecture: Option<String>,
    },
    /// Get details of a specific host
    Get {
        /// Host name or ID
        host: String,
    },
    /// Add a new host
    Add {
        /// Host name
        #[arg(long)]
        name: String,
        /// Host address (IP or hostname)
        #[arg(long)]
        address: String,
        /// qarax-node gRPC port (deploys reach SSH separately, see `host deploy --ssh-port`)
        #[arg(long, default_value = "50051")]
        port: i32,
        /// SSH user
        #[arg(long)]
        user: String,
        /// External SSH password reference (env://NAME or file:///absolute/path)
        #[arg(long)]
        credential_ref: Option<String>,
        /// Optional reservation class for policy-based placement
        #[arg(long)]
        reservation_class: Option<String>,
        /// Placement label in key=value form. Repeat to set multiple labels.
        #[arg(long = "label")]
        labels: Vec<String>,
    },
    /// Delete a host record (refused while VMs are placed on it)
    Delete {
        /// Host name or ID
        host: String,
    },
    /// Deploy a bootc image to a host
    Deploy {
        /// Host name or ID
        host: String,
        /// Bootc image reference to deploy
        #[arg(long)]
        image: String,
        /// SSH port override
        #[arg(long)]
        ssh_port: Option<u16>,
        /// SSH user override
        #[arg(long)]
        ssh_user: Option<String>,
        /// SSH password override
        #[arg(long)]
        ssh_password: Option<String>,
        /// Path to SSH private key
        #[arg(long)]
        ssh_key: Option<String>,
        /// Install bootc before switching (default: true)
        #[arg(long)]
        install_bootc: Option<bool>,
        /// Reboot after bootc switch (default: true)
        #[arg(long)]
        reboot: Option<bool>,
    },
    /// Initialize a host (connect via gRPC, mark as UP)
    Init {
        /// Host name or ID
        host: String,
    },
    /// Upgrade the node agent using the last deployed image and stored credentials
    Upgrade {
        /// Host name or ID
        host: String,
    },
    /// Mark a host in or out of maintenance mode
    Maintenance {
        #[command(subcommand)]
        command: MaintenanceCommand,
    },
    /// Manage host placement metadata used by the scheduler
    Placement {
        #[command(subcommand)]
        command: PlacementCommand,
    },
    /// Evacuate running or paused VMs from a host and leave it in maintenance
    Evacuate {
        /// Host name or ID
        host: String,
    },
    /// List GPUs on a host
    Gpus {
        /// Host name or ID
        host: String,
    },
    /// Show computed allocated vs total resources for a host
    Resources {
        /// Host name or ID
        host: String,
    },
}

#[derive(Subcommand)]
enum MaintenanceCommand {
    /// Put a host into maintenance mode
    Enter {
        /// Host name or ID
        host: String,
    },
    /// Return a host to the UP state
    Exit {
        /// Host name or ID
        host: String,
    },
}

#[derive(Subcommand)]
enum PlacementCommand {
    /// Update scheduler placement metadata for a host
    Set {
        /// Host name or ID
        host: String,
        /// Reservation class to assign to the host
        #[arg(long)]
        reservation_class: Option<String>,
        /// Clear the host reservation class
        #[arg(long, conflicts_with = "reservation_class")]
        clear_reservation_class: bool,
        /// Placement label in key=value form. Repeat to replace all labels.
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Clear all placement labels
        #[arg(long, conflicts_with = "labels")]
        clear_labels: bool,
    },
}

#[derive(Tabled)]
struct HostRow {
    #[tabled(rename = "ID")]
    id: String,
    #[tabled(rename = "Name")]
    name: String,
    #[tabled(rename = "Address")]
    address: String,
    #[tabled(rename = "Port")]
    port: i32,
    #[tabled(rename = "Status")]
    status: String,
    #[tabled(rename = "User")]
    host_user: String,
    #[tabled(rename = "CH Version")]
    ch_version: String,
    #[tabled(rename = "FC Version")]
    fc_version: String,
    #[tabled(rename = "Node Version")]
    node_version: String,
    #[tabled(rename = "CPUs")]
    total_cpus: String,
    #[tabled(rename = "Memory")]
    memory: String,
    #[tabled(rename = "Load")]
    load: String,
    #[tabled(rename = "Reservation")]
    reservation_class: String,
    #[tabled(rename = "Arch")]
    architecture: String,
}

#[derive(Tabled)]
struct GpuRow {
    #[tabled(rename = "ID")]
    id: String,
    #[tabled(rename = "PCI Address")]
    pci_address: String,
    #[tabled(rename = "Vendor")]
    vendor: String,
    #[tabled(rename = "Model")]
    model: String,
    #[tabled(rename = "VRAM")]
    vram: String,
    #[tabled(rename = "IOMMU Group")]
    iommu_group: i32,
    #[tabled(rename = "VM")]
    vm_id: String,
}

#[derive(Tabled)]
struct HostResourcesRow {
    #[tabled(rename = "Resource")]
    resource: String,
    #[tabled(rename = "Allocated")]
    allocated: String,
    #[tabled(rename = "Total")]
    total: String,
    #[tabled(rename = "Available")]
    available: String,
}

pub async fn run(args: HostArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    match args.command {
        HostCommand::List { architecture } => {
            let hosts = api::hosts::list(client, None, architecture.as_deref()).await?;
            if !matches!(output, OutputFormat::Table) {
                print_output(&hosts, output)?;
            } else {
                let rows: Vec<HostRow> = hosts
                    .iter()
                    .map(|h| HostRow {
                        id: h.id.to_string(),
                        name: h.name.clone(),
                        address: h.address.clone(),
                        port: h.port,
                        status: h.status.clone(),
                        host_user: h.host_user.clone(),
                        ch_version: h
                            .cloud_hypervisor_version
                            .clone()
                            .unwrap_or_else(|| "-".to_string()),
                        fc_version: h
                            .firecracker_version
                            .clone()
                            .unwrap_or_else(|| "-".to_string()),
                        node_version: {
                            let v = h.node_version.clone().unwrap_or_else(|| "-".to_string());
                            if h.update_available {
                                format!("{v} [outdated]")
                            } else {
                                v
                            }
                        },
                        total_cpus: h
                            .total_cpus
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                        memory: h
                            .total_memory_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "-".to_string()),
                        load: h
                            .load_average
                            .map(|l| format!("{:.2}", l))
                            .unwrap_or_else(|| "-".to_string()),
                        reservation_class: h
                            .reservation_class
                            .clone()
                            .unwrap_or_else(|| "-".to_string()),
                        architecture: h.architecture.clone().unwrap_or_else(|| "-".to_string()),
                    })
                    .collect();
                println!("{}", Table::new(rows).with(Style::psql()));
            }
        }

        HostCommand::Get { host } => {
            let h = api::hosts::get(client, &host).await?;
            if !matches!(output, OutputFormat::Table) {
                print_output(&h, output)?;
            } else {
                println!("ID:      {}", h.id);
                println!("Name:    {}", h.name);
                println!("Address: {}", h.address);
                println!("Port:    {}", h.port);
                println!("Status:  {}", h.status);
                if let Some(error) = &h.installation_error {
                    println!("Failure: {error}");
                }
                println!("User:    {}", h.host_user);
                println!("Arch:    {}", h.architecture.as_deref().unwrap_or("-"));
                println!("Reserve: {}", h.reservation_class.as_deref().unwrap_or("-"));
                if !h.placement_labels.is_empty() {
                    let labels = h
                        .placement_labels
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!("Labels:  {labels}");
                }
                if let Some(ch) = &h.cloud_hypervisor_version {
                    println!("CH:      {ch}");
                }
                if let Some(fc) = &h.firecracker_version {
                    println!("FC:      {fc}");
                }
                println!(
                    "EROFS:   {}",
                    if h.erofs_image_boot {
                        "boots images"
                    } else {
                        "no image boot"
                    }
                );
                if let Some(nv) = &h.node_version {
                    if h.update_available {
                        println!("Node:    {nv} [outdated - run 'host upgrade' to update]");
                    } else {
                        println!("Node:    {nv}");
                    }
                }
            }
        }

        HostCommand::Add {
            name,
            address,
            port,
            user,
            credential_ref,
            reservation_class,
            labels,
        } => {
            let placement_labels = parse_key_value_pairs(&labels)?;
            let new_host = NewHost {
                name,
                address,
                port,
                host_user: user,
                credential_ref,
                reservation_class,
                placement_labels,
            };
            let id = api::hosts::add(client, &new_host).await?;
            if !matches!(output, OutputFormat::Table) {
                print_output(&serde_json::json!({ "host_id": id }), output)?;
            } else {
                println!("Added host: {}", new_host.name);
                println!(
                    "Next: run 'qarax host init {}' to connect via gRPC and mark it UP.",
                    new_host.name
                );
            }
        }

        HostCommand::Delete { host } => {
            let id = resolve_host_id(client, &host).await?;
            api::hosts::delete(client, id).await?;
            println!("Deleted host: {host}");
        }

        HostCommand::Deploy {
            host,
            image,
            ssh_port,
            ssh_user,
            ssh_password,
            ssh_key,
            install_bootc,
            reboot,
        } => {
            let id = resolve_host_id(client, &host).await?;
            let req = DeployHostRequest {
                image,
                ssh_port,
                ssh_user,
                ssh_password,
                ssh_private_key_path: ssh_key,
                install_bootc,
                reboot,
            };
            api::hosts::deploy(client, id, &req).await?;
            println!("Host deployment started: {host}");
        }

        HostCommand::Init { host } => {
            let id = resolve_host_id(client, &host).await?;
            let host = api::hosts::init(client, id).await?;
            if !matches!(output, OutputFormat::Table) {
                print_output(&host, output)?;
            } else {
                println!("Initialized host: {} ({})", host.name, host.status);
                if let Some(ch) = &host.cloud_hypervisor_version {
                    println!("  Cloud Hypervisor: {ch}");
                }
                if let Some(fc) = &host.firecracker_version {
                    println!("  Firecracker:      {fc}");
                }
                println!(
                    "  EROFS boot:       {}",
                    if host.erofs_image_boot { "yes" } else { "no" }
                );
                if let Some(k) = &host.kernel_version {
                    println!("  Kernel:           {k}");
                }
                if let Some(nv) = &host.node_version {
                    println!("  Node:             {nv}");
                }
            }
        }

        HostCommand::Upgrade { host } => {
            let id = resolve_host_id(client, &host).await?;
            api::hosts::upgrade(client, id).await?;
            println!("Node upgrade started: {host}");
        }

        HostCommand::Maintenance { command } => match command {
            MaintenanceCommand::Enter { host } => {
                let id = resolve_host_id(client, &host).await?;
                api::hosts::update(
                    client,
                    id,
                    &UpdateHostRequest {
                        status: "maintenance".to_string(),
                    },
                )
                .await?;
                if !matches!(output, OutputFormat::Table) {
                    print_output(
                        &serde_json::json!({ "host_id": id, "status": "maintenance" }),
                        output,
                    )?;
                } else {
                    println!("Host entered maintenance: {host}");
                }
            }
            MaintenanceCommand::Exit { host } => {
                let id = resolve_host_id(client, &host).await?;
                api::hosts::update(
                    client,
                    id,
                    &UpdateHostRequest {
                        status: "up".to_string(),
                    },
                )
                .await?;
                if !matches!(output, OutputFormat::Table) {
                    print_output(
                        &serde_json::json!({ "host_id": id, "status": "up" }),
                        output,
                    )?;
                } else {
                    println!("Host returned to UP: {host}");
                }
            }
        },

        HostCommand::Placement { command } => match command {
            PlacementCommand::Set {
                host,
                reservation_class,
                clear_reservation_class,
                labels,
                clear_labels,
            } => {
                let current = api::hosts::get(client, &host).await?;
                let request = UpdateHostPlacementRequest {
                    reservation_class: if clear_reservation_class {
                        None
                    } else {
                        reservation_class.or(current.reservation_class.clone())
                    },
                    placement_labels: if clear_labels {
                        BTreeMap::new()
                    } else if labels.is_empty() {
                        current.placement_labels.clone()
                    } else {
                        parse_key_value_pairs(&labels)?
                    },
                };
                api::hosts::update_placement(client, current.id, &request).await?;
                if !matches!(output, OutputFormat::Table) {
                    print_output(
                        &serde_json::json!({
                            "host_id": current.id,
                            "reservation_class": request.reservation_class,
                            "placement_labels": request.placement_labels,
                        }),
                        output,
                    )?;
                } else {
                    println!("Updated placement metadata: {}", current.name);
                }
            }
        },

        HostCommand::Evacuate { host } => {
            let id = resolve_host_id(client, &host).await?;
            let resp = api::hosts::evacuate(client, id).await?;
            if !matches!(output, OutputFormat::Table) {
                print_output(&resp, output)?;
            } else {
                println!("Evacuating host: {host}");
                println!("Job:            {}", resp.job_id);
                crate::wait::wait_for_job(client, resp.job_id).await?;
            }
        }

        HostCommand::Gpus { host } => {
            let id = resolve_host_id(client, &host).await?;
            let gpus = api::hosts::list_gpus(client, id).await?;
            if !matches!(output, OutputFormat::Table) {
                print_output(&gpus, output)?;
            } else {
                let rows: Vec<GpuRow> = gpus
                    .iter()
                    .map(|g| GpuRow {
                        id: g.id.to_string(),
                        pci_address: g.pci_address.clone(),
                        vendor: g.vendor.clone().unwrap_or_else(|| "-".to_string()),
                        model: g.model.clone().unwrap_or_else(|| "-".to_string()),
                        vram: g
                            .vram_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "-".to_string()),
                        iommu_group: g.iommu_group,
                        vm_id: g
                            .vm_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    })
                    .collect();
                println!("{}", Table::new(rows).with(Style::psql()));
            }
        }

        HostCommand::Resources { host } => {
            let id = resolve_host_id(client, &host).await?;
            let resources = api::hosts::resources(client, id).await?;
            if !matches!(output, OutputFormat::Table) {
                print_output(&resources, output)?;
            } else {
                println!(
                    "Host: {} ({})",
                    host,
                    resources.architecture.as_deref().unwrap_or("unknown")
                );
                let rows = vec![
                    HostResourcesRow {
                        resource: "vCPU".to_string(),
                        allocated: resources.allocated_vcpus.to_string(),
                        total: resources
                            .total_cpus
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                        available: resources
                            .total_cpus
                            .map(|value| (i64::from(value) - resources.allocated_vcpus).to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    },
                    HostResourcesRow {
                        resource: "Memory".to_string(),
                        allocated: format_bytes(resources.allocated_memory_bytes),
                        total: resources
                            .total_memory_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "-".to_string()),
                        available: resources
                            .available_memory_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "-".to_string()),
                    },
                    HostResourcesRow {
                        resource: "Disk".to_string(),
                        allocated: "-".to_string(),
                        total: resources
                            .disk_total_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "-".to_string()),
                        available: resources
                            .disk_available_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "-".to_string()),
                    },
                ];
                println!("{}", Table::new(rows).with(Style::psql()));
            }
        }
    }

    Ok(())
}

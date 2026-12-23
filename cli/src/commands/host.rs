use std::collections::BTreeMap;

use clap::{Args, Subcommand};
use qarax_api::{
    host_gpus::HostGpu,
    hosts::{
        DeployHostRequest, Host, HostEvacuateResponse, HostPower, HostResourceCapacity, HostStatus,
        HostSystem, NewHost, NewHostPower, UpdateHostPlacementRequest, UpdateHostRequest,
    },
};

use super::{Change, parse_label};
use crate::{
    client::{Call, Client, NO_QUERY, create, delete, list, pick, resolve},
    output::{OutputFormat, bytes, emit, emit_list, or_dash, row},
    wait,
};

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
        #[arg(long = "label", value_parser = parse_label)]
        labels: Vec<(String, String)>,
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
    /// Confirm that a down host is off, so its HA VMs fail over
    ///
    /// Confirm only once the host is powered off, or cut off from its shared
    /// storage: its HA VMs then start on other hosts, and its other VMs can be
    /// stopped without it. If it still runs them, the copies write to the same
    /// disks and corrupt them.
    ConfirmFenced {
        /// Host name or ID
        host: String,
    },
    /// Manage how a host that stops answering is powered off
    ///
    /// A host that is down may still run its VMs. Powered off, it doesn't, so
    /// its HA VMs start on other hosts without anyone confirming it.
    Power {
        #[command(subcommand)]
        command: PowerCommand,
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
enum PowerCommand {
    /// Power a host off through the Redfish API of its management controller
    ///
    /// Shows the system the controller answers for: check that it is the host.
    /// With another machine's, that machine goes off, and the host's VMs may
    /// run twice.
    Set {
        /// Host name or ID
        host: String,
        /// The host's system, e.g. https://10.0.0.5/redfish/v1/Systems/1 (the
        /// controller lists its systems at /redfish/v1/Systems)
        #[arg(long)]
        redfish_url: String,
        /// Controller user that may read the system and reset it
        #[arg(long)]
        user: String,
        /// The user's password, by reference (env://NAME or
        /// file:///absolute/path, on the control plane)
        #[arg(long)]
        credential_ref: String,
        /// Take any TLS certificate, such as the controller's self-signed one:
        /// whoever can pose as the controller then gets the password
        #[arg(long)]
        skip_tls_verify: bool,
    },
    /// Show how a host is powered off
    Show {
        /// Host name or ID
        host: String,
    },
    /// Stop powering a host off
    Remove {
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
        #[arg(long = "label", value_parser = parse_label)]
        labels: Vec<(String, String)>,
        /// Clear all placement labels
        #[arg(long, conflicts_with = "labels")]
        clear_labels: bool,
    },
}

row!(Host, |host| {
    "ID": host.id,
    "Name": host.name,
    "Address": host.address,
    "Port": host.port,
    "Status": host.status,
    "User": host.host_user,
    "CH Version": or_dash(host.cloud_hypervisor_version.as_ref()),
    "FC Version": or_dash(host.firecracker_version.as_ref()),
    "Node Version": match (&host.node_version, host.update_available) {
        (Some(version), true) => format!("{version} [outdated]"),
        (version, _) => or_dash(version.as_ref()),
    },
    "CPUs": or_dash(host.total_cpus),
    "Memory": or_dash(host.total_memory_bytes.map(bytes)),
    "Load": or_dash(host.load_average.map(|load| format!("{load:.2}"))),
    "Reservation": or_dash(host.reservation_class.as_ref()),
    "Arch": or_dash(host.architecture.as_ref()),
});

row!(HostGpu, |gpu| {
    "ID": gpu.id,
    "PCI Address": gpu.pci_address,
    "Vendor": or_dash(gpu.vendor.as_ref()),
    "Model": or_dash(gpu.model.as_ref()),
    "VRAM": or_dash(gpu.vram_bytes.map(bytes)),
    "IOMMU Group": gpu.iommu_group,
    "VM": or_dash(gpu.vm_id),
});

pub async fn run(args: HostArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    match args.command {
        HostCommand::List { architecture } => {
            let hosts = list::<Host>(client, &[("architecture", architecture)]).await?;
            emit_list(&hosts, output)
        }
        HostCommand::Get { host } => emit(&host_named(client, &host).await?, output),
        HostCommand::Add {
            name,
            address,
            port,
            user,
            credential_ref,
            reservation_class,
            labels,
        } => {
            let new = NewHost {
                name,
                address,
                port,
                host_user: user,
                credential_ref,
                reservation_class,
                placement_labels: labels.into_iter().collect(),
            };
            let id = create::<Host>(client, &new).await?;
            match output {
                OutputFormat::Table => {
                    println!("Added host: {} ({id})", new.name);
                    println!(
                        "Next: run 'qarax host init {}' to connect via gRPC and mark it UP.",
                        new.name
                    );
                    Ok(())
                }
                OutputFormat::Json | OutputFormat::Yaml => {
                    emit(&serde_json::json!({ "id": id }), output)
                }
            }
        }
        HostCommand::Delete { host } => {
            delete::<Host>(client, resolve::<Host>(client, &host).await?).await?;
            println!("Deleted host: {host}");
            Ok(())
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
            let id = resolve::<Host>(client, &host).await?;
            let request = DeployHostRequest {
                image,
                ssh_port,
                ssh_user,
                ssh_password,
                ssh_private_key_path: ssh_key,
                install_bootc,
                reboot,
            };
            client
                .post(&format!("/hosts/{id}/deploy"))
                .json(&request)
                .call()
                .await?;
            println!("Host deployment started: {host}");
            Ok(())
        }
        HostCommand::Init { host } => {
            let id = resolve::<Host>(client, &host).await?;
            emit(
                &client
                    .post(&format!("/hosts/{id}/init"))
                    .fetch::<Host>()
                    .await?,
                output,
            )
        }
        HostCommand::Upgrade { host } => {
            let id = resolve::<Host>(client, &host).await?;
            client.post(&format!("/hosts/{id}/upgrade")).call().await?;
            println!("Node upgrade started: {host}");
            Ok(())
        }
        HostCommand::Maintenance { command } => match command {
            MaintenanceCommand::Enter { host } => {
                set_status(client, &host, HostStatus::Maintenance).await
            }
            MaintenanceCommand::Exit { host } => set_status(client, &host, HostStatus::Up).await,
        },
        HostCommand::ConfirmFenced { host } => set_status(client, &host, HostStatus::Fenced).await,
        HostCommand::Power { command } => match command {
            PowerCommand::Set {
                host,
                redfish_url,
                user,
                credential_ref,
                skip_tls_verify,
            } => {
                let id = resolve::<Host>(client, &host).await?;
                let power = NewHostPower {
                    redfish_url,
                    username: user,
                    credential_ref,
                    skip_tls_verify,
                };
                let system: HostSystem = client
                    .put(&format!("/hosts/{id}/power"))
                    .json(&power)
                    .fetch()
                    .await?;
                emit(&system, output)
            }
            PowerCommand::Show { host } => {
                let id = resolve::<Host>(client, &host).await?;
                let power: HostPower = client.get(&format!("/hosts/{id}/power")).fetch().await?;
                emit(&power, output)
            }
            PowerCommand::Remove { host } => {
                let id = resolve::<Host>(client, &host).await?;
                client.delete(&format!("/hosts/{id}/power")).call().await?;
                println!("Host {host} is no longer powered off");
                Ok(())
            }
        },
        HostCommand::Placement {
            command:
                PlacementCommand::Set {
                    host,
                    reservation_class,
                    clear_reservation_class,
                    labels,
                    clear_labels,
                },
        } => {
            let current = host_named(client, &host).await?;
            let labels = (!labels.is_empty()).then(|| labels.into_iter().collect());
            let request = UpdateHostPlacementRequest {
                reservation_class: Change::from_flags(
                    reservation_class.map(Some),
                    clear_reservation_class,
                )
                .apply(current.reservation_class, None),
                placement_labels: Change::from_flags(labels, clear_labels)
                    .apply(current.placement_labels, BTreeMap::new()),
            };
            client
                .put(&format!("/hosts/{}/placement", current.id))
                .json(&request)
                .call()
                .await?;
            emit(&request, output)
        }
        HostCommand::Evacuate { host } => {
            let id = resolve::<Host>(client, &host).await?;
            let accepted: HostEvacuateResponse = client
                .post(&format!("/hosts/{id}/evacuate"))
                .fetch()
                .await?;
            wait::follow(
                client,
                &format!("Evacuating host: {host}"),
                accepted.job_id,
                &accepted,
                output,
            )
            .await
        }
        HostCommand::Gpus { host } => {
            let id = resolve::<Host>(client, &host).await?;
            let gpus: Vec<HostGpu> = client.get(&format!("/hosts/{id}/gpus")).fetch().await?;
            emit_list(&gpus, output)
        }
        HostCommand::Resources { host } => {
            let id = resolve::<Host>(client, &host).await?;
            let resources: HostResourceCapacity = client
                .get(&format!("/hosts/{id}/resources"))
                .fetch()
                .await?;
            emit(&resources, output)
        }
    }
}

async fn set_status(client: &Client, host: &str, status: HostStatus) -> anyhow::Result<()> {
    let id = resolve::<Host>(client, host).await?;
    let request = UpdateHostRequest { status };
    client
        .patch(&format!("/hosts/{id}"))
        .json(&request)
        .call()
        .await?;
    println!("Host {host} is now {}", request.status);
    Ok(())
}

/// The host `name_or_id` names, from the list of hosts: the API has no GET
/// of one host.
async fn host_named(client: &Client, name_or_id: &str) -> anyhow::Result<Host> {
    pick(list::<Host>(client, &NO_QUERY).await?, name_or_id)
}

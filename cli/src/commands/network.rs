use clap::{Args, Subcommand};
use qarax_api::{
    hosts::Host,
    networks::{AttachHostRequest, IpAllocation, Network, NetworkHost, NewNetwork},
};

use crate::{
    client::{Call, Client, NO_QUERY, create, delete, get, list, resolve},
    output::{OutputFormat, created, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct NetworkArgs {
    #[command(subcommand)]
    command: NetworkCommand,
}

#[derive(Subcommand)]
enum NetworkCommand {
    /// List all networks
    List,
    /// Get details of a network
    Get {
        /// Network name or ID
        network: String,
    },
    /// Create a network
    Create {
        /// Network name
        #[arg(long)]
        name: String,
        /// Subnet in CIDR notation (e.g. 10.0.0.0/24)
        #[arg(long)]
        subnet: String,
        /// Gateway IP address (e.g. 10.0.0.1)
        #[arg(long)]
        gateway: Option<String>,
        /// DNS server IP address
        #[arg(long)]
        dns: Option<String>,
        /// Optional VPC name. Networks with the same VPC name can route between subnets across attached hosts.
        #[arg(long)]
        vpc: Option<String>,
        /// Network type: bridge (default), isolated (same-VPC traffic between
        /// hosts is routed without NAT) or passt
        #[arg(long, value_name = "TYPE", value_parser = ["bridge", "isolated", "passt"])]
        network_type: Option<String>,
    },
    /// Delete a network
    Delete {
        /// Network name or ID
        network: String,
    },
    /// Attach a network to a host (creates bridge + DHCP + NAT on the host)
    AttachHost {
        /// Network name or ID
        #[arg(long)]
        network: String,
        /// Host name or ID
        #[arg(long)]
        host: String,
        /// Bridge device name on the host (max 15 chars, e.g. qbr0)
        #[arg(long)]
        bridge_name: String,
        /// Parent NIC to bridge (e.g. eth0). If set, bridges the NIC instead of
        /// creating an isolated bridge — skips NAT. VMs get IPs from
        /// the upstream network.
        #[arg(long)]
        parent_interface: Option<String>,
    },
    /// Detach a network from a host
    DetachHost {
        /// Network name or ID
        #[arg(long)]
        network: String,
        /// Host name or ID
        #[arg(long)]
        host: String,
    },
    /// List the hosts a network is attached to
    Hosts {
        /// Network name or ID
        network: String,
    },
    /// List IP allocations for a network
    ListIps {
        /// Network name or ID
        network: String,
    },
}

row!(Network, |network| {
    "ID": network.id,
    "Name": network.name,
    "Subnet": network.subnet,
    "Gateway": or_dash(network.gateway.as_ref()),
    "VPC": or_dash(network.vpc_name.as_ref()),
    "Type": or_dash(network.network_type.as_ref()),
    "Status": network.status,
});

row!(NetworkHost, |host| {
    "Host ID": host.host_id,
    "Name": host.host_name,
    "Bridge": host.bridge_name,
});

row!(IpAllocation, |ip| {
    "IP": ip.ip_address,
    "VM": or_dash(ip.vm_id),
    "Allocated": ip.allocated_at,
});

pub async fn run(args: NetworkArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    let network_id = |network: String| async move { resolve::<Network>(client, &network).await };
    match args.command {
        NetworkCommand::List => emit_list(&list::<Network>(client, &NO_QUERY).await?, output),
        NetworkCommand::Get { network } => emit(
            &get::<Network>(client, network_id(network).await?).await?,
            output,
        ),
        NetworkCommand::Create {
            name,
            subnet,
            gateway,
            dns,
            vpc,
            network_type,
        } => {
            let new = NewNetwork {
                name,
                subnet,
                gateway,
                dns,
                vpc_name: vpc,
                network_type,
            };
            created("network", create::<Network>(client, &new).await?, output)
        }
        NetworkCommand::Delete { network } => {
            let id = network_id(network).await?;
            delete::<Network>(client, id).await?;
            println!("Deleted network: {id}");
            Ok(())
        }
        NetworkCommand::AttachHost {
            network,
            host,
            bridge_name,
            parent_interface,
        } => {
            let id = network_id(network.clone()).await?;
            let request = AttachHostRequest {
                host_id: resolve::<Host>(client, &host).await?,
                bridge_name,
                parent_interface,
            };
            client
                .post(&format!("/networks/{id}/hosts"))
                .json(&request)
                .call()
                .await?;
            println!("Attached network {network} to host {host}");
            Ok(())
        }
        NetworkCommand::DetachHost { network, host } => {
            let id = network_id(network.clone()).await?;
            let host_id = resolve::<Host>(client, &host).await?;
            client
                .delete(&format!("/networks/{id}/hosts/{host_id}"))
                .call()
                .await?;
            println!("Detached network {network} from host {host}");
            Ok(())
        }
        NetworkCommand::Hosts { network } => {
            let id = network_id(network).await?;
            let hosts: Vec<NetworkHost> =
                client.get(&format!("/networks/{id}/hosts")).fetch().await?;
            emit_list(&hosts, output)
        }
        NetworkCommand::ListIps { network } => {
            let id = network_id(network).await?;
            let ips: Vec<IpAllocation> = client.get(&format!("/networks/{id}/ips")).fetch().await?;
            emit_list(&ips, output)
        }
    }
}

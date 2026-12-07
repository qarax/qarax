use clap::{Args, Subcommand};
use qarax_api::{
    boot_sources::BootSource,
    networks::Network,
    storage_objects::StorageObject,
    vm_templates::{CreateVmTemplateFromVmRequest, NewVmTemplate, VmTemplate},
    vms::{BootMode, Hypervisor, ImageBoot, Vm},
};

use super::parse_size;
use crate::{
    client::{Call, Client, NO_QUERY, create, delete, get, list, resolve, resolve_opt},
    output::{OutputFormat, bytes, created, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct VmTemplateArgs {
    #[command(subcommand)]
    command: VmTemplateCommand,
}

#[derive(Subcommand)]
enum VmTemplateCommand {
    /// List all VM templates
    List,
    /// Get details of a VM template
    Get {
        /// VM template name or ID
        vm_template: String,
    },
    /// Create a new VM template, from flags or from an existing VM
    Create {
        /// VM template name
        #[arg(long)]
        name: String,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Create the template from an existing VM name or ID
        #[arg(long, conflicts_with = "spec")]
        from_vm: Option<String>,
        #[command(flatten)]
        spec: TemplateSpec,
    },
    /// Delete a VM template
    Delete {
        /// VM template name or ID
        vm_template: String,
    },
}

/// A template's settings, given one by one.
#[derive(Args)]
#[group(id = "spec", multiple = true)]
struct TemplateSpec {
    /// Hypervisor for VMs created from this template
    #[arg(long, value_enum)]
    hypervisor: Option<Hypervisor>,
    /// Number of vCPUs at boot
    #[arg(long)]
    vcpus: Option<i32>,
    /// Maximum vCPUs
    #[arg(long)]
    max_vcpus: Option<i32>,
    /// Memory size (e.g. 2GiB, or bytes)
    #[arg(long, value_parser = parse_size)]
    memory: Option<i64>,
    /// Boot source name or ID
    #[arg(long)]
    boot_source: Option<String>,
    /// Root disk storage object name or ID
    #[arg(long)]
    root_disk: Option<String>,
    /// Boot mode
    #[arg(long, value_enum)]
    boot_mode: Option<BootMode>,
    /// OCI image reference
    #[arg(long)]
    image_ref: Option<String>,
    /// How its VMs boot --image-ref, unless the request to create one
    /// says: overlaybd (when neither says; needs an OverlayBD pool on
    /// the host) or erofs (the host flattens the image into a read-only
    /// EROFS image mapped into the guest; the root's writes live in guest
    /// memory). Sandboxes boot their template's image this way.
    #[arg(long, value_enum, requires = "image_ref")]
    image_boot: Option<ImageBoot>,
    /// Network name or ID to attach the VM to
    #[arg(long)]
    network: Option<String>,
}

row!(VmTemplate, |template| {
    "ID": template.id,
    "Name": template.name,
    "Hypervisor": or_dash(template.hypervisor.as_ref()),
    "vCPUs": or_dash(template.boot_vcpus),
    "Memory": or_dash(template.memory_size.map(bytes)),
    "Image": or_dash(template.image_ref.as_ref()),
});

pub async fn run(
    args: VmTemplateArgs,
    client: &Client,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match args.command {
        VmTemplateCommand::List => emit_list(&list::<VmTemplate>(client, &NO_QUERY).await?, output),
        VmTemplateCommand::Get { vm_template } => {
            let id = resolve::<VmTemplate>(client, &vm_template).await?;
            emit(&get::<VmTemplate>(client, id).await?, output)
        }
        VmTemplateCommand::Create {
            name,
            description,
            from_vm: Some(vm),
            spec: _,
        } => {
            let vm = resolve::<Vm>(client, &vm).await?;
            let request = CreateVmTemplateFromVmRequest { name, description };
            let id = client
                .post(&format!("/vms/{vm}/template"))
                .json(&request)
                .fetch()
                .await?;
            created("VM template", id, output)
        }
        VmTemplateCommand::Create {
            name,
            description,
            from_vm: None,
            spec,
        } => {
            let new = NewVmTemplate {
                name,
                description,
                hypervisor: spec.hypervisor,
                boot_vcpus: spec.vcpus,
                max_vcpus: spec.max_vcpus,
                memory_size: spec.memory,
                boot_source_id: resolve_opt::<BootSource>(client, spec.boot_source.as_deref())
                    .await?,
                root_disk_object_id: resolve_opt::<StorageObject>(
                    client,
                    spec.root_disk.as_deref(),
                )
                .await?,
                boot_mode: spec.boot_mode,
                image_ref: spec.image_ref,
                image_boot: spec.image_boot,
                network_id: resolve_opt::<Network>(client, spec.network.as_deref()).await?,
                ..NewVmTemplate::default()
            };
            created(
                "VM template",
                create::<VmTemplate>(client, &new).await?,
                output,
            )
        }
        VmTemplateCommand::Delete { vm_template } => {
            let id = resolve::<VmTemplate>(client, &vm_template).await?;
            delete::<VmTemplate>(client, id).await?;
            println!("Deleted VM template: {id}");
            Ok(())
        }
    }
}

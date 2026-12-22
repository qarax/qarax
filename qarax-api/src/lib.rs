//! The REST API's request and response types, shared by the control plane
//! (`qarax`), which serves them, and the CLI, which sends and reads them.

pub mod audit_log;
pub mod backups;
pub mod boot_sources;
pub mod files;
pub mod host_gpus;
pub mod hosts;
pub mod instance_types;
pub mod jobs;
pub mod journal;
pub mod lifecycle_hooks;
pub mod network_interfaces;
pub mod networks;
pub mod processes;
pub mod security_groups;
pub mod snapshots;
pub mod storage_objects;
pub mod storage_pools;
pub mod template_pools;
pub mod transfers;
pub mod vm_disks;
pub mod vm_secrets;
pub mod vm_templates;
pub mod vms;

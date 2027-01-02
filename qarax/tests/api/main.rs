//! The HTTP integration tests, as one test binary: a module per resource, so
//! the control plane is linked into one executable and not one per file.

// Tests set up rows the API has no route for with ad hoc SQL, which needs no
// entry in the offline query cache.
#![allow(clippy::disallowed_methods)]

mod support;

mod audit_logs;
mod auth;
mod files;
mod host_power;
mod host_recovery;
mod hosts;
mod ingress;
mod journal;
mod lifecycle_hooks;
mod pagination;
mod processes;
mod security_groups;
mod snapshots;
mod storage_cleanup;
mod storage_pools;
mod template_pools;
mod ui;
mod vm_checkpoint;
mod vm_fork;
mod vm_secrets;
mod vm_suspend;
mod vm_templates;
mod vms;

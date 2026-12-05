//! The HTTP integration tests, as one test binary: a module per resource, so
//! the control plane is linked into one executable and not one per file.

// Tests set up rows the API has no route for with ad hoc SQL, which needs no
// entry in the offline query cache.
#![allow(clippy::disallowed_methods)]

mod support;

mod audit_logs;
mod auth;
mod files;
mod hosts;
mod lifecycle_hooks;
mod pagination;
mod processes;
mod sandbox_fork;
mod sandbox_pools;
mod snapshots;
mod storage_cleanup;
mod storage_pools;
mod vm_templates;
mod vms;
mod web_ui;

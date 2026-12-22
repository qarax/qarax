/// Shared OCI image configuration parsing structures.
///
/// Used by `erofs.rs` to deserialize the OCI image config blob fetched from a
/// registry.
use serde::{Deserialize, Serialize};

use crate::rpc::node::ImageBoot;

#[derive(Debug, Serialize, Deserialize)]
pub struct OciImageConfig {
    pub architecture: Option<String>,
    pub os: Option<String>,
    pub config: OciImageConfigDetails,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct OciImageConfigDetails {
    pub env: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
}

impl OciImageConfigDetails {
    /// The user the image names, if it does: an empty one is the OCI way of
    /// leaving it unset.
    pub fn named_user(&self) -> Option<&str> {
        self.user.as_deref().filter(|user| !user.is_empty())
    }

    /// The /.qarax-config.json qarax-init reads to start the image's workload,
    /// with what `boot` adds to it.
    pub fn qarax_init_config(&self, boot: &ImageBoot) -> serde_json::Value {
        // qarax-init sets them in order: a VM's variable replaces the image's.
        let mut env = self.env.clone().unwrap_or_default();
        env.extend(
            boot.env
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        serde_json::json!({
            "entrypoint": self.entrypoint.clone().unwrap_or_default(),
            "cmd": self.cmd.clone().unwrap_or_default(),
            "env": env,
            // The image's working directory: its entrypoint's, and the
            // default of the commands the guest agent runs. An empty one is
            // the OCI way of leaving it unset.
            "working_dir": self.working_dir.clone().filter(|dir| !dir.is_empty()),
            "user": self.named_user(),
            "trusted_ca": boot.trusted_ca,
        })
    }
}

/// Shared OCI image configuration parsing structures.
///
/// Used by `overlaybd/manager.rs` to deserialize the OCI image config blob
/// fetched from a registry.
use serde::{Deserialize, Serialize};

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
}

impl OciImageConfigDetails {
    /// The /.qarax-config.json qarax-init reads to start the image's workload.
    pub fn qarax_init_config(&self) -> serde_json::Value {
        serde_json::json!({
            "entrypoint": self.entrypoint.clone().unwrap_or_default(),
            "cmd": self.cmd.clone().unwrap_or_default(),
            "env": self.env.clone().unwrap_or_default(),
            // The image's working directory: its entrypoint's, and the
            // default of the commands the guest agent runs. An empty one is
            // the OCI way of leaving it unset.
            "working_dir": self.working_dir.clone().filter(|dir| !dir.is_empty()),
        })
    }
}

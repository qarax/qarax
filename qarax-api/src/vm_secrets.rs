use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// A secret for a VM to use without seeing it. The guest has a placeholder in
/// the environment variable `name`. In the headers of its HTTPS requests to
/// `hosts`, its host puts the value in the placeholder's place.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, ToSchema)]
pub struct NewVmSecret {
    pub name: String,
    /// Where the control plane reads the value: `env://VARIABLE` or
    /// `file:///path`, of its own environment and files. It is read each time
    /// the VM starts, wakes, is forked, migrates or has its security groups
    /// changed, and is never stored.
    pub credential_ref: String,
    /// Hostnames, or `*.example.com` for every name under one. They are
    /// trusted with the value: what they answer goes to the guest as it is.
    pub hosts: Vec<String>,
}

/// A secret a VM uses. Neither its value nor where that comes from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, ToSchema)]
pub struct VmSecret {
    /// The guest's environment variable with the secret's placeholder.
    pub name: String,
    /// Where the secret may be sent.
    pub hosts: Vec<String>,
}

impl From<NewVmSecret> for VmSecret {
    fn from(secret: NewVmSecret) -> Self {
        Self {
            name: secret.name,
            hosts: secret.hosts,
        }
    }
}

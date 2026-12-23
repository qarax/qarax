//! Powers hosts off through their management controllers (BMCs) with the
//! Redfish API, which answers whatever state the host itself is in.

use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use qarax_api::hosts::{HostSystem, NewHostPower};
use reqwest::{Client, Url};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

/// Controllers are slow computers.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a system may take to go off once told to.
const OFF_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// A host, as the system it is to its management controller.
pub struct Controller {
    client: Client,
    system: Url,
    username: String,
    password: SecretString,
}

/// The parts of a Redfish `ComputerSystem` that qarax reads.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ComputerSystem {
    /// Null while the controller doesn't know.
    power_state: Option<String>,
    host_name: Option<String>,
    model: Option<String>,
    serial_number: Option<String>,
    #[serde(default)]
    actions: Actions,
}

#[derive(Deserialize, Default)]
struct Actions {
    #[serde(rename = "#ComputerSystem.Reset")]
    reset: Option<Action>,
}

#[derive(Deserialize)]
struct Action {
    target: String,
}

impl ComputerSystem {
    /// `PoweringOff` isn't: only a system that is off runs no VMs.
    fn is_off(&self) -> bool {
        self.power_state.as_deref() == Some("Off")
    }

    fn reset_target(&self) -> Result<&str> {
        let reset = self.actions.reset.as_ref();
        Ok(&reset
            .context("the system can't be powered off: it has no #ComputerSystem.Reset action")?
            .target)
    }
}

impl Controller {
    pub fn new(power: &NewHostPower, password: SecretString) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .tls_danger_accept_invalid_certs(power.skip_tls_verify)
                .build()?,
            system: power.redfish_url.parse()?,
            username: power.username.clone(),
            password,
        })
    }

    /// The system, which can be powered off.
    pub async fn system(&self) -> Result<HostSystem> {
        let system = self.read().await?;
        system.reset_target()?;
        Ok(HostSystem {
            off: system.is_off(),
            host_name: system.host_name,
            model: system.model,
            serial_number: system.serial_number,
        })
    }

    /// Power the system off, without asking its operating system. Returns
    /// once the controller reads it as off: that it took the request doesn't
    /// say so.
    pub async fn power_off(&self) -> Result<()> {
        let system = self.read().await?;
        if system.is_off() {
            return Ok(());
        }
        let reset = self.system.join(system.reset_target()?)?;
        ensure!(
            reset.origin() == self.system.origin(),
            "the system's reset action is on another server: {reset}"
        );
        self.client
            .post(reset)
            .basic_auth(&self.username, Some(self.password.expose_secret()))
            .json(&serde_json::json!({ "ResetType": "ForceOff" }))
            .send()
            .await?
            .error_for_status()?;

        tokio::time::timeout(OFF_TIMEOUT, async {
            loop {
                tokio::time::sleep(POLL_INTERVAL).await;
                if self.read().await?.is_off() {
                    return Ok(());
                }
            }
        })
        .await
        .with_context(|| format!("the system isn't off {OFF_TIMEOUT:?} after it was told to be"))?
    }

    async fn read(&self) -> Result<ComputerSystem> {
        Ok(self
            .client
            .get(self.system.clone())
            .basic_auth(&self.username, Some(self.password.expose_secret()))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
}

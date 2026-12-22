//! Secrets a VM uses without seeing them. The guest has a placeholder of each
//! in its environment, and its host's gateway puts the value in the
//! placeholder's place in requests to the secret's hosts. Stored here is where
//! the values come from; [`crate::network_policy`] reads the values themselves
//! each time it sends a node the VM's policy.

use std::collections::{HashMap, HashSet};

use common::hostname::HostnamePattern;
pub use qarax_api::vm_secrets::{NewVmSecret, VmSecret};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, PgTransaction, types::Json};
use tracing::error;
use uuid::Uuid;

use crate::{errors::Error, secret_provider::validate_credential_ref};

/// A VM's secrets, without their values.
pub struct VmSecrets {
    pub secrets: Vec<StoredSecret>,
    /// Signs what the gateway shows the guest for the secrets' hosts. PEM.
    pub ca_certificate: String,
    pub ca_key: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StoredSecret {
    #[serde(flatten)]
    pub secret: NewVmSecret,
    pub placeholder: String,
}

impl VmSecrets {
    /// The guest's environment variables with the placeholders.
    pub fn env(&self) -> HashMap<String, String> {
        self.secrets
            .iter()
            .map(|stored| (stored.secret.name.clone(), stored.placeholder.clone()))
            .collect()
    }
}

/// Check secrets from a request. Their hosts come back the way they are
/// compared: in lower case.
pub fn validate(secrets: Vec<NewVmSecret>) -> Result<Vec<NewVmSecret>, Error> {
    let mut names = HashSet::new();
    secrets
        .into_iter()
        .map(|secret| {
            let NewVmSecret {
                name,
                credential_ref,
                hosts,
            } = secret;
            let invalid =
                |why: String| Error::UnprocessableEntity(format!("secret {name:?}: {why}"));
            let mut characters = name.chars();
            let is_variable = characters
                .next()
                .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
                && characters.all(|next| next == '_' || next.is_ascii_alphanumeric());
            if !is_variable {
                return Err(invalid(
                    "its name must be one of an environment variable".into(),
                ));
            }
            if !names.insert(name.clone()) {
                return Err(invalid("there are two with this name".into()));
            }
            validate_credential_ref(&credential_ref).map_err(|e| invalid(e.to_string()))?;
            if hosts.is_empty() {
                return Err(invalid("it needs the hosts it may be sent to".into()));
            }
            let hosts = hosts
                .iter()
                .map(|host| match host.parse::<HostnamePattern>() {
                    Ok(pattern) => Ok(pattern.to_string()),
                    Err(e) => Err(invalid(format!("host {host:?}: {e}"))),
                })
                .collect::<Result<_, _>>()?;
            Ok(NewVmSecret {
                name,
                credential_ref,
                hosts,
            })
        })
        .collect()
}

/// Give a new VM `secrets` (none: nothing), with placeholders and a CA of its
/// own.
pub async fn create_tx(
    tx: &mut PgTransaction<'_>,
    vm_id: Uuid,
    secrets: &[NewVmSecret],
) -> Result<(), Error> {
    if secrets.is_empty() {
        return Ok(());
    }
    let secrets: Vec<StoredSecret> = secrets
        .iter()
        .map(|secret| StoredSecret {
            secret: secret.clone(),
            placeholder: format!("qarax-secret-{}", Uuid::new_v4().simple()),
        })
        .collect();
    let (ca_certificate, ca_key) = new_ca(vm_id).map_err(|e| {
        error!(vm_id = %vm_id, error = %e, "Failed to make a VM's CA");
        Error::InternalServerError
    })?;
    sqlx::query!(
        r#"
INSERT INTO vm_secrets (vm_id, secrets, ca_certificate, ca_key)
VALUES ($1, $2, $3, $4)
        "#,
        vm_id,
        Json(secrets) as _,
        ca_certificate,
        ca_key
    )
    .execute(tx.as_mut())
    .await?;
    Ok(())
}

/// A CA's certificate and key, in PEM. Python's default checks want the key
/// usage.
fn new_ca(vm_id: Uuid) -> Result<(String, String), rcgen::Error> {
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params
        .distinguished_name
        .push(DnType::CommonName, format!("qarax VM {vm_id}"));
    Ok((params.self_signed(&key)?.pem(), key.serialize_pem()))
}

/// Give `fork_vm_id` the secrets of `source_vm_id`: it starts from a memory
/// that has their placeholders and trusts their CA.
pub async fn copy_for_fork_tx(
    tx: &mut PgTransaction<'_>,
    source_vm_id: Uuid,
    fork_vm_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
INSERT INTO vm_secrets (vm_id, secrets, ca_certificate, ca_key)
SELECT $2, secrets, ca_certificate, ca_key FROM vm_secrets WHERE vm_id = $1
        "#,
        source_vm_id,
        fork_vm_id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(())
}

pub async fn get(pool: &PgPool, vm_id: Uuid) -> Result<Option<VmSecrets>, sqlx::Error> {
    let row = sqlx::query!(
        r#"
SELECT secrets AS "secrets: Json<Vec<StoredSecret>>", ca_certificate, ca_key
FROM vm_secrets
WHERE vm_id = $1
        "#,
        vm_id
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| VmSecrets {
        secrets: row.secrets.0,
        ca_certificate: row.ca_certificate,
        ca_key: row.ca_key,
    }))
}

/// The VMs with secrets that are up on a host.
pub async fn list_vms_up_on_host(pool: &PgPool, host_id: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
SELECT vm.id
FROM vms vm
JOIN vm_secrets ON vm_secrets.vm_id = vm.id
WHERE vm.host_id = $1 AND vm.status IN ('RUNNING', 'PAUSED')
ORDER BY vm.id
        "#,
        host_id
    )
    .fetch_all(pool)
    .await
}

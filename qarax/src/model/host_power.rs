//! How to power each host off without its help ([`crate::redfish`]).

pub use qarax_api::hosts::{HostPower, HostSystem, NewHostPower};
use reqwest::Url;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{errors::Error, secret_provider::validate_credential_ref};

pub fn validate(power: &NewHostPower) -> Result<(), Error> {
    let invalid = |why: &str| Error::UnprocessableEntity(format!("redfish_url {why}"));
    let url: Url = power
        .redfish_url
        .parse()
        .map_err(|e| invalid(&format!("isn't a URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid("must be an http or https URL"));
    }
    // It is stored and shown.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            "must not hold credentials: use username and credential_ref",
        ));
    }
    validate_credential_ref(&power.credential_ref)
        .map_err(|e| Error::UnprocessableEntity(e.to_string()))
}

pub async fn get(pool: &PgPool, host_id: Uuid) -> Result<Option<NewHostPower>, sqlx::Error> {
    sqlx::query_as!(
        NewHostPower,
        "SELECT redfish_url, username, credential_ref, skip_tls_verify \
         FROM host_power WHERE host_id = $1",
        host_id
    )
    .fetch_optional(pool)
    .await
}

pub async fn set(pool: &PgPool, host_id: Uuid, power: &NewHostPower) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
INSERT INTO host_power (host_id, redfish_url, username, credential_ref, skip_tls_verify)
VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (host_id) DO UPDATE SET
    redfish_url = EXCLUDED.redfish_url,
    username = EXCLUDED.username,
    credential_ref = EXCLUDED.credential_ref,
    skip_tls_verify = EXCLUDED.skip_tls_verify
        "#,
        host_id,
        power.redfish_url,
        power.username,
        power.credential_ref,
        power.skip_tls_verify
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Returns whether the host had any.
pub async fn delete(pool: &PgPool, host_id: Uuid) -> Result<bool, sqlx::Error> {
    let deleted = sqlx::query!("DELETE FROM host_power WHERE host_id = $1", host_id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted == 1)
}

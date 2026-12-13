use validator::ValidationErrors;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("an internal database error occurred")]
    Sqlx(sqlx::Error),

    #[error("validation error in request body")]
    InvalidEntity(#[from] ValidationErrors),

    #[error("{0}")]
    UnprocessableEntity(String),

    #[error("{0}")]
    Conflict(String),

    #[error("internal server error")]
    InternalServerError,

    #[error("not found")]
    NotFound,

    /// What was asked for existed, but was deleted.
    #[error("{0}")]
    Gone(String),

    #[error("{0}")]
    TooManyRequests(String),

    /// Something qarax relies on, such as a node or a guest agent, failed.
    #[error("{0}")]
    BadGateway(String),

    /// Something qarax relies on, such as a guest agent whose VM is still
    /// booting, can't take the request yet: it may be made again.
    #[error("{0}")]
    ServiceUnavailable(String),

    /// Something qarax relies on, such as a node or a guest agent, didn't
    /// answer in time.
    #[error("{0}")]
    GatewayTimeout(String),

    #[error("missing or invalid API token")]
    Unauthorized,
}

/// A delete or update refused because another row's foreign key refers to the
/// row: foreign_key_violation (23503), or restrict_violation (23001), which
/// PostgreSQL 18 reports instead for a key declared ON DELETE RESTRICT.
fn is_foreign_key_violation(db_err: &dyn sqlx::error::DatabaseError) -> bool {
    matches!(db_err.code().as_deref(), Some("23503" | "23001"))
}

fn unique_violation_message(db_err: &dyn sqlx::error::DatabaseError) -> String {
    // Constraint names follow the pattern `{table}_{column}_key`.
    // Parse them to produce a human-friendly message.
    if let Some(constraint) = db_err.constraint() {
        let parts: Vec<&str> = constraint.splitn(3, '_').collect();
        if parts.len() >= 2 {
            let resource = parts[0];
            // Strip trailing "_key" suffix to get the column name(s).
            let field = constraint
                .strip_prefix(&format!("{}_", resource))
                .and_then(|s| s.strip_suffix("_key"))
                .unwrap_or(parts[1]);
            return format!(
                "{} with this {} already exists",
                to_singular_title(resource),
                field
            );
        }
    }
    "resource with this value already exists".to_string()
}

fn to_singular_title(s: &str) -> String {
    let singular = s.trim_suffix('s');
    let mut c = singular.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        match err {
            sqlx::Error::RowNotFound => Error::NotFound,
            sqlx::Error::Database(ref db_err) if db_err.code().as_deref() == Some("23505") => {
                let msg = unique_violation_message(db_err.as_ref());
                Error::Conflict(msg)
            }
            sqlx::Error::Database(ref db_err)
                if is_foreign_key_violation(db_err.as_ref())
                    && db_err.constraint() == Some("vm_disks_upper_storage_object_id_fkey") =>
            {
                Error::Conflict(
                    "Storage object is still used as a persistent VM write layer".into(),
                )
            }
            sqlx::Error::Database(ref db_err)
                if is_foreign_key_violation(db_err.as_ref())
                    && db_err.constraint() == Some("storage_objects_storage_pool_id_fkey") =>
            {
                Error::Conflict("Storage pool still has storage objects; delete them first".into())
            }
            sqlx::Error::Database(ref db_err)
                if is_foreign_key_violation(db_err.as_ref())
                    && matches!(
                        db_err.constraint(),
                        Some("vm_disks_storage_object_id_fkey" | "storage_cleanup_pool_id_fkey")
                    ) =>
            {
                Error::Conflict("Storage is still in use or has pending file cleanup".into())
            }
            sqlx::Error::Database(ref db_err)
                if db_err.code().as_deref() == Some("23514")
                    && db_err.constraint() == Some("storage_pool_capacity") =>
            {
                Error::UnprocessableEntity("Insufficient storage pool capacity".into())
            }
            sqlx::Error::Database(ref db_err)
                if db_err.code().as_deref() == Some("23514")
                    && db_err.constraint() == Some("storage_object_size_nonnegative") =>
            {
                Error::UnprocessableEntity("size_bytes must not be negative".into())
            }
            _ => {
                tracing::error!(error = %err, error.debug = ?err, "database error");
                Error::Sqlx(err)
            }
        }
    }
}

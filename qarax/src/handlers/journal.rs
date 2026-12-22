//! The journal of a VM's guest: making a call as a step of it, and reading it.

use axum::{
    Extension,
    extract::{Path, Query},
};
use http::StatusCode;
use serde::Deserialize;
use tracing::{Instrument, instrument};
use utoipa::IntoParams;
use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    handlers::{ApiResponse, Result},
    model::{
        journal::{self, JournalCall, JournalOutcome},
        vms,
    },
    pagination::{JournalStepPage, PageQuery, PageRequest},
};

/// Make `call`, a call that changes the guest of `vm_id`, as the next step of
/// its journal: `made` runs once the step is recorded, and not at all if it
/// can't be. `outcome` is what the journal says of its result.
///
/// The call goes on when its caller goes away, as one that gives up on a long
/// exec does, so that the journal has its outcome.
pub(super) async fn step<T: Send + 'static>(
    env: &App,
    vm_id: Uuid,
    call: JournalCall,
    made: impl Future<Output = Result<T>> + Send + 'static,
    outcome: impl FnOnce(&T) -> JournalOutcome + Send + 'static,
) -> Result<T> {
    let step = journal::begin(env.pool(), vm_id, &call).await?;
    let env = env.clone();
    let made = async move {
        let result = made.await;
        let outcome = match &result {
            Ok(value) => outcome(value),
            Err(e) => JournalOutcome::Failed {
                error: e.to_string(),
            },
        };
        // The call was made, so its caller gets its result all the same: an
        // error would have them make it again.
        if let Err(e) = journal::finish(env.pool(), vm_id, step, &outcome).await {
            tracing::error!(vm_id = %vm_id, step, error = %e, "Failed to record a step's outcome");
        }
        result
    };
    tokio::spawn(made.in_current_span()).await.map_err(|e| {
        tracing::error!(vm_id = %vm_id, step, error = %e, "A guest call panicked");
        Error::InternalServerError
    })?
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct JournalQuery {
    /// Only the steps after this one (default 0: all)
    #[serde(default)]
    pub after_step: i64,
}

/// Read a VM's journal
///
/// The calls made through this API that changed the VM's guest, oldest first:
/// the commands run, files written and signals sent, and the snapshots the VM
/// was restored from. Each is a step, numbered before it went to the guest,
/// with what came of it; one refused before it went to the guest, such as an
/// invalid command, is none. A step whose command ran on when its exec
/// returned gets the command's exit once a `GET .../processes/{process_id}`
/// sees it. A fork's journal starts with its source's steps up to the fork
/// (`forked_at_step`). What changes the guest some other way, such as an SSH
/// session or a reboot, isn't in it. It goes with the VM.
#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/journal",
    operation_id = "read_journal",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        JournalQuery,
        PageQuery
    ),
    responses(
        (status = 200, description = "A page of steps, oldest first", body = JournalStepPage),
        (status = 404, description = "VM not found"),
        (status = 422, description = "Invalid limit or cursor"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn vm_journal(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Query(query): Query<JournalQuery>,
    Query(page): Query<PageQuery>,
) -> Result<ApiResponse<JournalStepPage>> {
    let page = PageRequest::try_from(page)?;
    vms::get(env.pool(), vm_id).await?;
    let steps = journal::list(env.pool(), vm_id, query.after_step, &page).await?;
    Ok(ApiResponse {
        data: JournalStepPage::new(steps, &page, |step| (step.step.to_string(), vm_id)),
        code: StatusCode::OK,
    })
}

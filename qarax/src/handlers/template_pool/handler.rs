use axum::{Extension, Json, extract::Path};
use http::StatusCode;
use tracing::instrument;
use uuid::Uuid;

use crate::{
    App,
    model::{
        template_pool_members,
        template_pools::{self, ConfigureTemplatePoolRequest, TemplatePool},
        vm_templates,
    },
    pagination::{PageQuery, PageRequest},
    template_pool_manager,
};

use super::super::{ApiResponse, Result};

#[utoipa::path(
    get,
    path = "/v1/template-pools",
    params(PageQuery),
    responses(
        (status = 200, description = "The templates' pools, by template name", body = crate::pagination::TemplatePoolPage),
        (status = 422, description = "Invalid limit or cursor"),
        (status = 500, description = "Internal server error")
    ),
    tag = "template-pools"
)]
#[instrument(skip(env))]
pub async fn list(
    Extension(env): Extension<App>,
    axum::extract::Query(page): axum::extract::Query<PageQuery>,
) -> Result<ApiResponse<crate::pagination::TemplatePoolPage>> {
    let page = PageRequest::try_from(page)?;
    let pools = template_pools::list(env.pool(), &page).await?;
    Ok(ApiResponse {
        data: crate::pagination::TemplatePoolPage::new(pools, &page, |pool| {
            (pool.vm_template_name.clone(), pool.id)
        }),
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    get,
    path = "/v1/vm-templates/{vm_template_id}/pool",
    params(
        ("vm_template_id" = uuid::Uuid, Path, description = "VM template unique identifier")
    ),
    responses(
        (status = 200, description = "The template's pool", body = TemplatePool),
        (status = 404, description = "The template has no pool"),
        (status = 500, description = "Internal server error")
    ),
    tag = "template-pools"
)]
#[instrument(skip(env))]
pub async fn get(
    Extension(env): Extension<App>,
    Path(vm_template_id): Path<Uuid>,
) -> Result<ApiResponse<TemplatePool>> {
    let pool = template_pools::get_by_template(env.pool(), vm_template_id).await?;
    Ok(ApiResponse {
        data: pool,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    put,
    path = "/v1/vm-templates/{vm_template_id}/pool",
    params(
        ("vm_template_id" = uuid::Uuid, Path, description = "VM template unique identifier")
    ),
    request_body = ConfigureTemplatePoolRequest,
    responses(
        (status = 200, description = "Pool configured", body = TemplatePool),
        (status = 422, description = "Invalid pool configuration"),
        (status = 500, description = "Internal server error")
    ),
    tag = "template-pools"
)]
#[instrument(skip(env, body))]
pub async fn put(
    Extension(env): Extension<App>,
    Path(vm_template_id): Path<Uuid>,
    Json(body): Json<ConfigureTemplatePoolRequest>,
) -> Result<ApiResponse<TemplatePool>> {
    if body.min_ready < 0 {
        return Err(crate::errors::Error::UnprocessableEntity(
            "min_ready must be greater than or equal to 0".into(),
        ));
    }
    if body.seed_hosts < 1 {
        return Err(crate::errors::Error::UnprocessableEntity(
            "seed_hosts must be at least 1".into(),
        ));
    }
    if body.seed_hosts != 1 && !body.fork {
        return Err(crate::errors::Error::UnprocessableEntity(
            "seed_hosts is for a pool that forks".into(),
        ));
    }

    // A template that doesn't exist is a 404, not a foreign key violation.
    vm_templates::get(env.pool(), vm_template_id).await?;

    let pool = template_pools::upsert(env.pool(), vm_template_id, &body)
        .await
        .map_err(crate::errors::Error::Sqlx)?;
    Ok(ApiResponse {
        data: pool,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    delete,
    path = "/v1/vm-templates/{vm_template_id}/pool",
    params(
        ("vm_template_id" = uuid::Uuid, Path, description = "VM template unique identifier")
    ),
    responses(
        (status = 204, description = "Pool deleted"),
        (status = 404, description = "The template has no pool"),
        (status = 500, description = "Internal server error")
    ),
    tag = "template-pools"
)]
#[instrument(skip(env))]
pub async fn delete(
    Extension(env): Extension<App>,
    Path(vm_template_id): Path<Uuid>,
) -> Result<StatusCode> {
    let pool = template_pools::get_config(env.pool(), vm_template_id)
        .await
        .map_err(crate::errors::Error::Sqlx)?
        .ok_or(crate::errors::Error::NotFound)?;

    let members = template_pool_members::list_by_pool(env.pool(), pool.id)
        .await
        .map_err(crate::errors::Error::Sqlx)?;
    for member in members {
        template_pool_manager::destroy_member(env.pool(), member).await;
    }

    let mut tx = env.pool().begin().await?;
    template_pools::delete_tx(&mut tx, vm_template_id)
        .await
        .map_err(crate::errors::Error::Sqlx)?;
    tx.commit().await.map_err(crate::errors::Error::Sqlx)?;

    Ok(StatusCode::NO_CONTENT)
}

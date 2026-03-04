use crate::models::PatchApplication;
use crate::repository::app_repo::{get_application_internal, patch_application};
use actix_web::{web, HttpResponse, Responder};
use sqlx::PgPool;
use uuid::Uuid;

/// Internal endpoint for agent to get app status (no auth required)
pub async fn internal_get_app(
    pool: web::Data<PgPool>,
    path: web::Path<Uuid>,
) -> impl Responder {
    let app_id = path.into_inner();

    match get_application_internal(pool.get_ref(), app_id).await {
        Ok(app) => HttpResponse::Ok().json(app),
        Err(e) => {
            eprintln!("Internal get error: {}", e);
            HttpResponse::NotFound().finish()
        }
    }
}

/// Internal endpoint for agent to update app status (no auth required)
pub async fn internal_patch_app(
    pool: web::Data<PgPool>,
    path: web::Path<Uuid>,
    patch: web::Json<PatchApplication>,
) -> impl Responder {
    let app_id = path.into_inner();

    match patch_application(pool.get_ref(), app_id, &patch).await {
        Ok(_) => HttpResponse::Ok().body("Updated"),
        Err(e) => {
            eprintln!("Internal patch error: {}", e);
            HttpResponse::InternalServerError().finish()
        }
    }
}

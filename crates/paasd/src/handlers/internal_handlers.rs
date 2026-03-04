use crate::models::PatchApplication;
use crate::repository::app_repo::patch_application;
use actix_web::{web, HttpResponse, Responder};
use sqlx::PgPool;
use uuid::Uuid;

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

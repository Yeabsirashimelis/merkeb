//! Copies of backups, and of the server's own data, outside the server.

use crate::auth::AdminUser;
use crate::error::{ApiError, ApiResult};
use crate::offsite::{self, Store};
use crate::repo::{databases, settings};
use crate::snapshot::{self, Scratch};
use crate::state::AppState;
use actix_web::{HttpResponse, web};
use futures::StreamExt;
use serde::Deserialize;
use shared::{OffsiteSettings, OffsiteStatus, RecoveryKey};
use tokio_util::io::ReaderStream;

/// `GET /offsite` — where copies go and how far along they are.
pub async fn status(state: web::Data<AppState>, _admin: AdminUser) -> ApiResult<HttpResponse> {
    let store = offsite::configured(&state).await;
    let (copied, waiting, error) = databases::copy_counts(&state.db).await?;
    let snapshot_at = settings::text(&state.db, settings::SNAPSHOT_AT)
        .await?
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(&text).ok())
        .map(|at| at.to_utc());
    Ok(HttpResponse::Ok().json(OffsiteStatus {
        configured: store.is_some(),
        endpoint: store.as_ref().map(|s| s.endpoint.clone()),
        region: store.as_ref().map(|s| s.region.clone()),
        bucket: store.as_ref().map(|s| s.bucket.clone()),
        prefix: store.as_ref().map(|s| s.prefix.clone()),
        access_key: store.as_ref().map(|s| s.access_key.clone()),
        copied,
        waiting,
        error,
        snapshot_at,
        snapshot_error: settings::text(&state.db, settings::SNAPSHOT_ERROR).await?,
    }))
}

/// `PUT /offsite` — name the storage. It is tried before it is kept.
pub async fn set(
    state: web::Data<AppState>,
    _admin: AdminUser,
    body: web::Json<OffsiteSettings>,
) -> ApiResult<HttpResponse> {
    let body = body.into_inner();
    let store = Store {
        endpoint: body.endpoint,
        region: body.region.unwrap_or_default(),
        bucket: body.bucket,
        prefix: body.prefix.unwrap_or_default(),
        access_key: body.access_key,
        secret_key: body.secret_key,
    }
    .checked()
    .map_err(ApiError::bad_request)?;
    store.check().await.map_err(ApiError::bad_request)?;

    // Another place: what was copied to the old one is not in this one.
    let before = offsite::configured(&state).await;
    let same_place = before.as_ref().is_some_and(|old| {
        old.endpoint == store.endpoint && old.bucket == store.bucket && old.prefix == store.prefix
    });
    if !same_place {
        databases::forget_copies(&state.db).await?;
        settings::remove(&state.db, settings::SNAPSHOT_AT).await?;
        settings::remove(&state.db, settings::SNAPSHOTS).await?;
    }
    settings::remove(&state.db, settings::SNAPSHOT_ERROR).await?;
    let text = serde_json::to_string(&store).map_err(ApiError::internal)?;
    settings::set(&state.db, settings::OFFSITE, &state.vault.seal(&text)).await?;
    let recovery_key = snapshot::recovery_key(&state)
        .await
        .map_err(ApiError::internal)?;
    state.wake_offsite();
    Ok(HttpResponse::Ok().json(RecoveryKey { recovery_key }))
}

/// `DELETE /offsite` — stop copying. What is in the storage stays there.
pub async fn remove(state: web::Data<AppState>, _admin: AdminUser) -> ApiResult<HttpResponse> {
    if offsite::configured(&state).await.is_none() {
        return Err(ApiError::not_found("No storage for copies is set"));
    }
    settings::remove(&state.db, settings::OFFSITE).await?;
    settings::remove(&state.db, settings::SNAPSHOT_AT).await?;
    settings::remove(&state.db, settings::SNAPSHOT_ERROR).await?;
    settings::remove(&state.db, settings::SNAPSHOTS).await?;
    databases::forget_copies(&state.db).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "removed": true })))
}

/// `GET /offsite/key` — the key that opens snapshots of this server.
pub async fn key(state: web::Data<AppState>, _admin: AdminUser) -> ApiResult<HttpResponse> {
    let recovery_key = snapshot::recovery_key(&state)
        .await
        .map_err(ApiError::internal)?;
    Ok(HttpResponse::Ok().json(RecoveryKey { recovery_key }))
}

#[derive(Deserialize)]
pub struct SnapshotQuery {
    /// Leave the databases' backups out.
    #[serde(default)]
    no_backups: bool,
}

/// `GET /snapshot` — this server's own data in one sealed file, with the
/// newest backup of every database unless asked not to.
pub async fn download(
    state: web::Data<AppState>,
    _admin: AdminUser,
    query: web::Query<SnapshotQuery>,
) -> ApiResult<HttpResponse> {
    let path = snapshot::build(&state, !query.no_backups, true)
        .await
        .map_err(ApiError::conflict)?;
    let scratch = Scratch(path);
    let file = tokio::fs::File::open(&scratch.0).await?;
    let size = file.metadata().await?.len();
    // The file goes when the last of it has been sent, or the download
    // is given up.
    let stream = ReaderStream::new(file).map(move |chunk| {
        let _held = &scratch;
        chunk
    });
    Ok(HttpResponse::Ok()
        .content_type("application/octet-stream")
        .insert_header(("X-Archive-Size", size.to_string()))
        .streaming(stream))
}

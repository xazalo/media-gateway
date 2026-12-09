use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, StatusCode},
    response::Response,
    Json,
};
use serde::Serialize;

use crate::traffic::TrafficTracker;
use crate::AppState;

#[derive(Debug, Serialize)]
pub struct MediaInfoResponse {
    pub key: String,
    pub cdn_url: String,
    pub size: u64,
    pub content_type: String,
}

/// `GET /media/*key` — only reachable with the internal API key (see main.rs).
///
/// This is a service-to-service channel: the backend verifies permissions and
/// sets its own Cache-Control, so no browser/cookie/optional-JWT auth lives
/// here anymore (audit R2: an unauthenticated download used to leak any key).
/// Traffic is accounted globally (no user identity is propagated over this
/// channel; the backend owns that information).
pub async fn handle_download(
    Path(key): Path<String>,
    State(state): State<AppState>,
) -> Result<Response, StatusCode> {
    let tracker = TrafficTracker::new(
        state.db.clone(),
        state.redis.clone(),
        state.config.traffic.clone(),
    );

    let user_id = None;
    let status = tracker.check_limits(user_id).await.map_err(|e| {
        tracing::error!("Failed to check limits: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    if !status.can_serve {
        tracing::warn!(
            action = ?status.action,
            "Traffic limit reached, blocking download"
        );
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    let (data, content_type) = state.s3.get_object(&key).await.map_err(|e| {
        tracing::error!("Failed to get object: {}", e);
        StatusCode::NOT_FOUND
    })?;

    let size = data.len() as u64;

    if let Err(e) = tracker.record_download(user_id, size).await {
        tracing::error!("Failed to record download: {}", e);
    }

    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, size)
        // Never let an intermediary cache private objects from this origin.
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header("X-Traffic-Action", format!("{:?}", status.action));

    if status.throttled {
        response = response.header("X-RateLimit-Remaining", "0");
    }

    response
        .body(Body::from(data))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn handle_media_info(
    Path(key): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<MediaInfoResponse>, StatusCode> {
    // HEAD instead of GET: the old implementation downloaded the whole object
    // just to report its size.
    let (size, content_type) = state
        .s3
        .head_object(&key)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let cdn_url = state.s3.get_cdn_url(&key);

    Ok(Json(MediaInfoResponse {
        key,
        cdn_url,
        size,
        content_type,
    }))
}

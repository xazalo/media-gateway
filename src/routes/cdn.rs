use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, StatusCode},
    response::Response,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::AppState;

/// Maximum number of keys accepted in a single purge call.
const MAX_PURGE_KEYS: usize = 100;
/// Bunny management API endpoint (premise to confirm in T11, see audit §9).
const BUNNY_PURGE_URL: &str = "https://api.bunny.net/purge";

/// Only keys emitted by `S3Client::generate_key` (`uploads/{ts}/{uuid}-{file}`)
/// may ever be read/deleted/purged through the gateway. Blocks path traversal,
/// encoded paths and query/fragment smuggling (audit R6, T1 pending item).
pub fn is_allowed_key(key: &str) -> bool {
    key.len() <= 512
        && key.starts_with("uploads/")
        && !key.contains("..")
        && !key.contains('%')
        && !key.contains('?')
        && !key.contains('#')
        && !key.contains('\\')
        && !key.contains('\0')
        && key
            .split('/')
            .all(|segment| !segment.is_empty() && segment != ".")
}

/// `GET /cdn/*key` — read-only HTTPS origin for the Bunny Pull Zone.
///
/// Reachable only with `X-CDN-Origin-Key` (middleware in `main.rs`). Bunny
/// caches both public and private photos here; access control happens at the
/// edge with short-lived signed URLs (T6/T11), never at this origin. This is
/// the ONLY route of the gateway that can be reached from the Internet, and it
/// is deny-by-default when `BUNNY_ORIGIN_KEY` is not configured.
pub async fn handle_cdn_download(
    Path(key): Path<String>,
    State(state): State<AppState>,
) -> Result<Response, StatusCode> {
    if !is_allowed_key(&key) {
        tracing::warn!(key = %key, "Rejected CDN origin key");
        return Err(StatusCode::NOT_FOUND);
    }

    let (data, content_type) = state.s3.get_object(&key).await.map_err(|e| {
        tracing::warn!(key = %key, error = %e, "CDN origin fetch failed");
        StatusCode::NOT_FOUND
    })?;

    let size = data.len() as u64;

    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, size)
        // Bunny is the only authorised cache on this path. A short TTL bounds
        // the residual revocation window (audit R7); the Pull Zone settings
        // in T11 decide the final edge TTL.
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(data))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// `DELETE /internal/media/*key` — removes the object and its binding (T7).
/// Protected by the internal API key in `main.rs`.
pub async fn handle_internal_delete(
    Path(key): Path<String>,
    State(state): State<AppState>,
) -> Result<StatusCode, StatusCode> {
    if !is_allowed_key(&key) {
        return Err(StatusCode::BAD_REQUEST);
    }

    state.s3.delete(&key).await.map_err(|e| {
        tracing::error!(key = %key, error = %e, "Failed to delete object from S3");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    if let Err(e) = state.db.delete_upload(&key).await {
        // Do not fail the deletion: the object is already gone.
        tracing::error!(key = %key, error = %e, "Failed to delete upload binding");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct PurgeRequest {
    pub keys: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PurgeResponse {
    pub purged: usize,
}

/// `POST /internal/purge` — invalidates CDN cache entries after a delete,
/// privacy change or permission revocation (T7). Protected by the internal
/// API key; requires `BUNNY_API_KEY` (503 otherwise, never a silent no-op).
pub async fn handle_internal_purge(
    State(state): State<AppState>,
    Json(payload): Json<PurgeRequest>,
) -> Result<Json<PurgeResponse>, StatusCode> {
    let api_key = state
        .config
        .bunny_api_key
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    if payload.keys.is_empty() || payload.keys.len() > MAX_PURGE_KEYS {
        return Err(StatusCode::BAD_REQUEST);
    }
    if payload.keys.iter().any(|key| !is_allowed_key(key)) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let http = reqwest::Client::new();
    for key in &payload.keys {
        let url = state.s3.get_cdn_url(key);
        let response = http
            .post(BUNNY_PURGE_URL)
            .query(&[("url", url.as_str())])
            .header("AccessKey", api_key)
            .send()
            .await
            .map_err(|e| {
                tracing::error!(key = %key, error = %e, "Bunny purge request failed");
                StatusCode::BAD_GATEWAY
            })?;
        if !response.status().is_success() {
            tracing::error!(key = %key, status = %response.status(), "Bunny purge rejected");
            return Err(StatusCode::BAD_GATEWAY);
        }
    }

    Ok(Json(PurgeResponse {
        purged: payload.keys.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::is_allowed_key;

    #[test]
    fn accepts_generated_upload_keys() {
        assert!(is_allowed_key(
            "uploads/1730000000/550e8400-e29b-41d4-a716-446655440000-foto.jpg"
        ));
        assert!(is_allowed_key("uploads/1730000000/uuid-video.mp4"));
    }

    #[test]
    fn rejects_traversal_and_smuggling() {
        for key in [
            "",
            "uploads/",
            "uploads//x.jpg",
            "uploads/./x.jpg",
            "uploads/../secret.jpg",
            "uploads/%2e%2e/secret.jpg",
            "uploads/x.jpg?token=abc",
            "uploads/x.jpg#frag",
            "uploads\\x.jpg",
            "other/123/x.jpg",
            &format!("uploads/{}", "a".repeat(600)),
        ] {
            assert!(!is_allowed_key(key), "should reject {key:?}");
        }
    }
}

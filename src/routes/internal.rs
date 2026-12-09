use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, StatusCode},
    response::Response,
    Json,
};
use serde::Serialize;
use uuid::Uuid;

use crate::AppState;

#[derive(Debug, Serialize)]
pub struct UploadOwnerResponse {
    pub user_id: Uuid,
}

/// Maps the stored binding to the internal API response (404 if unbound).
fn owner_response(owner: Option<Uuid>) -> Result<UploadOwnerResponse, StatusCode> {
    owner
        .map(|user_id| UploadOwnerResponse { user_id })
        .ok_or(StatusCode::NOT_FOUND)
}

/// `GET /internal/uploads/*key` — who uploaded this storage key.
/// Used by the backend before storing a `storage_key` in the `media` table.
/// Protected by the internal API key (see `main.rs`), same as the media proxy.
pub async fn handle_upload_owner(
    Path(key): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<UploadOwnerResponse>, StatusCode> {
    let owner = state.db.upload_owner(&key).await.map_err(|e| {
        tracing::error!(key = %key, error = %e, "Failed to look up upload owner");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    owner_response(owner).map(Json)
}

/// Internal endpoint for backend to fetch media from Object Storage.
/// Protected by API key (not JWT), so only the backend can access it.
pub async fn handle_internal_download(
    Path(key): Path<String>,
    State(state): State<AppState>,
) -> Result<Response, StatusCode> {
    let (data, content_type) = state.s3.get_object(&key).await.map_err(|e| {
        tracing::error!(key = %key, error = %e, "Failed to get object from S3");
        StatusCode::NOT_FOUND
    })?;

    let size = data.len() as u64;

    // Service-to-service channel: the backend proxy sets Cache-Control based on
    // the real visibility, so no intermediary should cache this body.
    let response = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, size)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(data))
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to build response");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbound_key_is_404() {
        assert_eq!(owner_response(None).unwrap_err(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn bound_key_returns_owner() {
        let id = Uuid::from_u128(42);
        let body = serde_json::to_value(owner_response(Some(id)).unwrap()).unwrap();
        assert_eq!(body["user_id"], id.to_string());
    }
}

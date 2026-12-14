use axum::{
    extract::{Multipart, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::auth::AuthUser;
use crate::media_sanitize;
use crate::AppState;

const MAX_IMAGE_BYTES: u64 = 15 * 1024 * 1024;
const MAX_VIDEO_BYTES: u64 = 60 * 1024 * 1024;

const IMAGE_TYPES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    // SVG queda excluido: es un documento XML activo (XSS almacenado) y el
    // proxy Nitro ya lo rechaza. El gateway no debe ser más permisivo.
];

const VIDEO_TYPES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/x-m4v",
    "video/ogg",
];

#[derive(Debug, Serialize, Deserialize)]
pub struct UploadResponse {
    /// Relative URL to access media via backend proxy: /api/media/{id}
    /// Note: The {id} will be assigned by the backend after creating the media record
    pub url: String,
    /// Storage key in Object Storage (internal use only, never expose to frontend)
    pub storage_key: String,
    /// File size in bytes
    pub size: u64,
    /// MIME type
    pub mime_type: String,
    /// Original filename
    pub filename: String,
    /// Media ID (UUID) - to be used after backend creates the media record
    /// For now, this is a placeholder that the backend will replace
    pub media_id: Option<String>,
}

pub async fn handle_upload(
    State(state): State<AppState>,
    auth_user: AuthUser,
    mut multipart: Multipart,
) -> Result<Json<UploadResponse>, StatusCode> {
    let field = multipart
        .next_field()
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .ok_or(StatusCode::BAD_REQUEST)?;

    let content_type = field
        .content_type()
        .unwrap_or("application/octet-stream")
        .to_string();

    let filename = field.file_name().unwrap_or("file").to_string();

    let data = field.bytes().await.map_err(|_| StatusCode::BAD_REQUEST)?;

    let is_image = IMAGE_TYPES.contains(&content_type.as_str());
    let is_video = VIDEO_TYPES.contains(&content_type.as_str());

    if !is_image && !is_video {
        tracing::error!("Unsupported content type: {}", content_type);
        return Err(StatusCode::BAD_REQUEST);
    }

    let max_size = if is_video {
        MAX_VIDEO_BYTES
    } else {
        MAX_IMAGE_BYTES
    };
    if data.len() as u64 > max_size {
        tracing::error!("File too large: {} bytes", data.len());
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }

    // El `Content-Type` del multipart lo controla el cliente: se comprueba la
    // firma real y, en imágenes, se eliminan EXIF/GPS, XMP, IPTC y comentarios
    // antes de que los bytes lleguen al bucket (y por tanto a la CDN/descargas).
    if !media_sanitize::matches_magic(&content_type, &data) {
        tracing::error!(
            "Declared MIME does not match file signature: {}",
            content_type
        );
        return Err(StatusCode::BAD_REQUEST);
    }
    let clean = if is_image {
        media_sanitize::strip_image_metadata(&content_type, &data).ok_or_else(|| {
            tracing::error!("Invalid or truncated image: {}", content_type);
            StatusCode::BAD_REQUEST
        })?
    } else {
        data.clone()
    };

    let key = state.s3.generate_key(&filename);
    state
        .s3
        .upload(&key, clean.clone(), &content_type)
        .await
        .map_err(|e| {
            tracing::error!("Failed to upload: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    // The backend accepts a `storage_key` from the client (via the Nitro proxy),
    // so record who uploaded it *before* answering: otherwise any authenticated
    // user could create a media row pointing at somebody else's object (audit R1).
    if let Err(e) = state.db.record_upload(&key, auth_user.id).await {
        tracing::error!(key = %key, error = %e, "Failed to record upload binding");
        // Do not leave an unbound object in the private bucket.
        if let Err(delete_err) = state.s3.delete(&key).await {
            tracing::error!(key = %key, error = %delete_err, "Failed to roll back upload");
        }
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }

    tracing::info!(
        user_id = %auth_user.id,
        key = %key,
        size = clean.len(),
        original_size = data.len(),
        mime = %content_type,
        "File uploaded (metadata stripped)"
    );

    // Return storage_key for backend to create media record
    // The backend will assign a media_id and return /api/media/{id} to the frontend
    Ok(Json(UploadResponse {
        url: String::new(), // Will be set by backend after creating media record
        storage_key: key,
        size: clean.len() as u64,
        mime_type: content_type,
        filename,
        media_id: None, // Will be set by backend
    }))
}

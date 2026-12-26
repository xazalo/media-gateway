use axum::{
    extract::{Multipart, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::auth::AuthUser;
use crate::media_sanitize;
use crate::slots::PerUserSlots;
use crate::AppState;

pub const MAX_IMAGE_BYTES: u64 = 15 * 1024 * 1024;
/// Cada subida está entera en memoria: hasta unas dos veces su tamaño mientras
/// se lee. Con vídeos de 60 MB, 6 a la vez son unos 720 MB en el peor caso; si
/// se sube, subir también `mem_limit` en el compose.
const MAX_UPLOADS: usize = 6;
static UPLOAD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_UPLOADS);
/// Lo que espera una subida a que se libere una plaza antes del 503. Mientras,
/// su cuerpo no se lee, así que no ocupa memoria.
const UPLOAD_QUEUE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// La web sube las fotos de 3 en 3; las demás del mismo usuario esperan.
static USER_UPLOADS: PerUserSlots = PerUserSlots::new(3);
/// Una subida casi parada ocupa la plaza de otro: pasado el margen inicial, su
/// media no puede bajar de esta velocidad.
const MIN_UPLOAD_BYTES_PER_SEC: f64 = 32.0 * 1024.0;
const SLOW_UPLOAD_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

pub fn body_limit(video_max: u64) -> usize {
    (video_max.max(MAX_IMAGE_BYTES) + 1024 * 1024) as usize
}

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
    multipart: Multipart,
) -> Result<Json<UploadResponse>, StatusCode> {
    let queued = tokio::time::Instant::now();
    let _user_permit = USER_UPLOADS
        .acquire(auth_user.id, UPLOAD_QUEUE_WAIT)
        .await
        .ok_or(StatusCode::TOO_MANY_REQUESTS)?;
    let wait = UPLOAD_QUEUE_WAIT.saturating_sub(queued.elapsed());
    let _permit = wait_for_slot(&UPLOAD_SLOTS, wait).await?;
    let (data, content_type, filename, is_image, max_size) =
        read_upload(multipart, state.config.video.max_upload_size).await?;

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

    if clean.len() as u64 > max_size {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let key = state
        .s3
        .generate_key(&content_type)
        .ok_or(StatusCode::BAD_REQUEST)?;
    // Reserve BEFORE PUT; failed/crashed uploads remain unready and are
    // reconciled after 24h. A duplicate key must never overwrite an object.
    state
        .db
        .record_upload(&key, auth_user.id)
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to reserve upload key");
            StatusCode::SERVICE_UNAVAILABLE
        })?;
    tokio::time::timeout(
        std::time::Duration::from_secs(180),
        state.s3.upload(&key, clean.clone(), &content_type),
    )
    .await
    .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
    .map_err(|error| {
        tracing::error!(%error, "S3 upload failed");
        StatusCode::BAD_GATEWAY
    })?;
    state.db.mark_upload_ready(&key).await.map_err(|error| {
        tracing::error!(%error, "failed to finalize upload; pending reconciliation");
        StatusCode::SERVICE_UNAVAILABLE
    })?;

    tracing::info!(
        user_id = %auth_user.id,
        key = %key,
        size = clean.len(),
        original_size = data.len(),
        mime = %content_type,
        "File uploaded"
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

async fn wait_for_slot(
    slots: &tokio::sync::Semaphore,
    wait: std::time::Duration,
) -> Result<tokio::sync::SemaphorePermit<'_>, StatusCode> {
    match tokio::time::timeout(wait, slots.acquire()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => {
            tracing::warn!("upload capacity reached");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

/// axum da 500 si la conexión se corta a mitad, pero es el cliente quien se ha
/// ido (cerró la página o canceló), no un fallo del servidor.
fn read_error(error: axum::extract::multipart::MultipartError) -> StatusCode {
    match error.status() {
        StatusCode::INTERNAL_SERVER_ERROR => StatusCode::BAD_REQUEST,
        status => status,
    }
}

/// Shared multipart reader; does not need S3/DB/Redis (also used by HTTP tests).
async fn read_upload(
    mut multipart: Multipart,
    video_max: u64,
) -> Result<(bytes::Bytes, String, String, bool, u64), StatusCode> {
    let started = tokio::time::Instant::now();
    // Hasta cuándo se espera lo siguiente, según lo ya recibido.
    let deadline = |received: usize| {
        let earned = std::time::Duration::from_secs_f64(received as f64 / MIN_UPLOAD_BYTES_PER_SEC);
        (started + std::time::Duration::from_secs(180))
            .min(started + SLOW_UPLOAD_GRACE + earned)
            .min(tokio::time::Instant::now() + std::time::Duration::from_secs(30))
    };
    let mut field = tokio::time::timeout_at(deadline(0), multipart.next_field())
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(read_error)?
        .ok_or(StatusCode::BAD_REQUEST)?;

    let content_type = field
        .content_type()
        .unwrap_or("application/octet-stream")
        .to_string();

    let filename = field
        .file_name()
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_string();
    if filename.len() > 1024 || filename.chars().any(char::is_control) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let is_image = IMAGE_TYPES.contains(&content_type.as_str());
    let is_video = VIDEO_TYPES.contains(&content_type.as_str());

    if !is_image && !is_video {
        tracing::error!("Unsupported content type: {}", content_type);
        return Err(StatusCode::BAD_REQUEST);
    }

    let max_size = if is_video { video_max } else { MAX_IMAGE_BYTES };
    let mut data = bytes::BytesMut::new();
    while let Some(chunk) = tokio::time::timeout_at(deadline(data.len()), field.chunk())
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(read_error)?
    {
        if (data.len() as u64).saturating_add(chunk.len() as u64) > max_size {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        data.extend_from_slice(&chunk);
    }
    drop(field);
    if tokio::time::timeout_at(deadline(data.len()), multipart.next_field())
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(read_error)?
        .is_some()
        || data.is_empty()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let data = data.freeze();

    Ok((data, content_type, filename, is_image, max_size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::DefaultBodyLimit, http::Request, routing::post, Router};
    use tower::ServiceExt;

    async fn receive(m: Multipart) -> Result<StatusCode, StatusCode> {
        read_upload(m, 60 * 1024 * 1024).await?;
        Ok(StatusCode::OK)
    }
    async fn send(size: usize, mime: &str, second: bool) -> StatusCode {
        let app = Router::new()
            .route("/", post(receive))
            .layer(DefaultBodyLimit::max(body_limit(60 * 1024 * 1024)));
        let mut body=format!("--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.jpg\"\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
        body.resize(body.len() + size, b'a');
        if second {
            body.extend_from_slice(
                b"\r\n--x\r\nContent-Disposition: form-data; name=\"extra\"\r\n\r\nextra",
            );
        }
        body.extend_from_slice(b"\r\n--x--\r\n");
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header("content-type", "multipart/form-data; boundary=x")
            .body(Body::from(body))
            .unwrap();
        app.oneshot(req).await.unwrap().status()
    }
    #[tokio::test]
    async fn uploads_wait_for_a_slot_and_give_up_after_the_limit() {
        use std::time::Duration;
        let slots = tokio::sync::Semaphore::new(1);
        let busy = wait_for_slot(&slots, Duration::ZERO).await.unwrap();
        assert_eq!(
            wait_for_slot(&slots, Duration::from_millis(20))
                .await
                .unwrap_err(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let (queued, ()) = tokio::join!(wait_for_slot(&slots, Duration::from_secs(5)), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(busy);
        });
        assert!(queued.is_ok());
    }

    /// Sube `total` bytes en trozos de `chunk`, uno por segundo.
    async fn send_slowly(chunk: usize, total: usize) -> StatusCode {
        let app = Router::new().route("/", post(receive));
        let head = b"--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\nContent-Type: image/jpeg\r\n\r\n";
        let mut parts = vec![head.to_vec()];
        parts.extend((0..total / chunk).map(|_| vec![b'a'; chunk]));
        parts.push(b"\r\n--x--\r\n".to_vec());
        let body = futures_util::stream::unfold(parts.into_iter(), |mut parts| async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let part = parts.next()?;
            Some((Ok::<_, std::io::Error>(part), parts))
        });
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header("content-type", "multipart/form-data; boundary=x")
            .body(Body::from_stream(body))
            .unwrap();
        app.oneshot(req).await.unwrap().status()
    }

    #[tokio::test(start_paused = true)]
    async fn an_almost_stopped_upload_gives_its_slot_back() {
        let started = tokio::time::Instant::now();
        assert_eq!(send_slowly(100, 10_000).await, StatusCode::REQUEST_TIMEOUT);
        assert!(started.elapsed().as_secs() <= 21);
        // Lenta pero viva: 40 KiB/s durante 45 s.
        assert_eq!(send_slowly(40 * 1024, 45 * 40 * 1024).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_client_that_leaves_is_not_a_server_error() {
        let app = Router::new().route("/", post(receive));
        let head = "--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\nContent-Type: image/jpeg\r\n\r\nabc";
        let gone = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let body = futures_util::stream::iter([Ok(head), Err(gone)]);
        let req = Request::builder()
            .method("POST")
            .uri("/")
            .header("content-type", "multipart/form-data; boundary=x")
            .body(Body::from_stream(body))
            .unwrap();
        let status = app.oneshot(req).await.unwrap().status();
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn multipart_reader_uses_real_limits() {
        assert_eq!(
            send(10 * 1024 * 1024, "image/jpeg", false).await,
            StatusCode::OK
        );
        assert_eq!(
            send(15 * 1024 * 1024 + 1, "image/jpeg", false).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            send(50 * 1024 * 1024, "video/mp4", false).await,
            StatusCode::OK
        );
        assert_eq!(
            send(61 * 1024 * 1024, "video/mp4", false).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(send(1, "image/jpeg", true).await, StatusCode::BAD_REQUEST);
        assert_eq!(
            send(1, "image/svg+xml", false).await,
            StatusCode::BAD_REQUEST
        );
    }
}

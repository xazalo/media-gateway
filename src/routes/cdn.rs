use axum::{
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode},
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
        && !key.chars().any(char::is_control)
        && key
            .split('/')
            .all(|segment| !segment.is_empty() && segment != ".")
}

/// `GET /cdn/*key` — read-only HTTPS origin for the Bunny Pull Zone.
///
/// Disabled for all mutable media. The origin secret is still checked by
/// middleware; it does not authorize end users. Purge API remains available.
pub async fn handle_cdn_download(
    Path(key): Path<String>,
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    // Existing media has mutable ACLs; an origin secret cannot enforce a viewer's ACL.
    let _ = (key, state, method, headers);
    Err(StatusCode::FORBIDDEN)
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
    state.db.delete_upload(&key).await.map_err(|e| {
        tracing::error!(key = %key, error = %e, "Failed to delete upload binding; retry DELETE");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    if state.config.bunny_edge_auth_confirmed || state.config.bunny_api_key.is_some() {
        purge_keys(&state, std::slice::from_ref(&key)).await?;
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
    if payload.keys.is_empty() || payload.keys.len() > MAX_PURGE_KEYS {
        return Err(StatusCode::BAD_REQUEST);
    }
    if payload.keys.iter().any(|key| !is_allowed_key(key)) {
        return Err(StatusCode::BAD_REQUEST);
    }

    purge_keys(&state, &payload.keys).await?;
    Ok(Json(PurgeResponse {
        purged: payload.keys.len(),
    }))
}

async fn purge_keys(state: &AppState, keys: &[String]) -> Result<(), StatusCode> {
    let api_key = state
        .config
        .bunny_api_key
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if state.config.bunny_cdn_url.is_empty() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    static HTTP: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let http = HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("HTTP client")
    });
    for key in keys {
        let url = state.s3.get_cdn_url(key);
        let response = http
            .post(BUNNY_PURGE_URL)
            .query(&[("url", url.as_str())])
            .header("AccessKey", api_key)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| {
                tracing::error!(key=%key,error=%e,"Bunny purge request failed");
                StatusCode::BAD_GATEWAY
            })?;
        if !response.status().is_success() {
            tracing::error!(key=%key,status=%response.status(),"Bunny purge rejected");
            return Err(StatusCode::BAD_GATEWAY);
        }
    }
    Ok(())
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

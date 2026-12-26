use crate::{
    traffic::{LimitAction, TrafficTracker},
    AppState,
};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::Response,
    Json,
};
use serde::Serialize;
use std::time::Duration;
use uuid::Uuid;

static DOWNLOAD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(128);

#[derive(Debug, Serialize)]
pub struct MediaInfoResponse {
    pub key: String,
    pub cdn_url: String,
    pub size: u64,
    pub content_type: String,
}

/// Resolve a single HTTP byte range. Multiple ranges are intentionally unsupported.
fn resolve_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (a, b) = value.strip_prefix("bytes=")?.split_once('-')?;
    if size == 0 {
        return None;
    }
    let parse = |s: &str| {
        if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
            None
        } else {
            s.parse::<u64>().ok()
        }
    };
    if a.is_empty() {
        let count = parse(b)?;
        if count == 0 {
            return None;
        }
        return Some((size.saturating_sub(count), size - 1));
    }
    let start = parse(a)?;
    let end = if b.is_empty() {
        size - 1
    } else {
        parse(b)?.min(size - 1)
    };
    (start <= end && start < size).then_some((start, end))
}

pub async fn handle_download(
    Path(key): Path<String>,
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    serve(&state, &key, &method, &headers, false).await
}

pub(crate) async fn serve(
    state: &AppState,
    key: &str,
    method: &Method,
    headers: &HeaderMap,
    cdn: bool,
) -> Result<Response, StatusCode> {
    if !super::cdn::is_allowed_key(key) {
        return Err(StatusCode::NOT_FOUND);
    }
    // Only handlers protected by X-API-Key may attribute a request to a user.
    let id_from = |name: &str| {
        if cdn {
            return Ok(None);
        }
        headers
            .get(name)
            .map(|v| {
                v.to_str()
                    .ok()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .ok_or(StatusCode::BAD_REQUEST)
            })
            .transpose()
    };
    let user = id_from("X-Media-User-Id")?;
    // Someone without an account, as a daily id the backend derives from the IP.
    let visitor = id_from("X-Media-Visitor-Id")?;
    if let Some(user_id) = user.or(visitor) {
        match tokio::time::timeout(
            Duration::from_secs(3),
            state.redis.check_hourly_rate_limit(
                &format!("download:{user_id}"),
                state.config.traffic.max_requests_per_hour,
            ),
        )
        .await
        {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Err(StatusCode::TOO_MANY_REQUESTS),
            _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }
    let permit = DOWNLOAD_SLOTS
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (size, content_type) =
        tokio::time::timeout(Duration::from_secs(20), state.s3.head_object(key))
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
            .map_err(|e| {
                tracing::warn!(error=%e,"S3 HEAD failed");
                StatusCode::BAD_GATEWAY
            })?
            .ok_or(StatusCode::NOT_FOUND)?;
    let cache = if cdn {
        "public, max-age=300"
    } else {
        "private, no-store"
    };
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCEPT_RANGES, "bytes");
    // HEAD never consumes a body or download quota. Ignore Range for HEAD and
    // If-Range (we do not expose validators, so return the full representation).
    if *method == Method::HEAD {
        return response
            .header(header::CONTENT_LENGTH, size)
            .body(Body::empty())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
    }
    let range = if headers.contains_key(header::IF_RANGE) {
        None
    } else if let Some(value) = headers.get(header::RANGE) {
        match value.to_str().ok().and_then(|v| resolve_range(v, size)) {
            Some(r) => Some(r),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Body::empty())
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    } else {
        None
    };
    let length = range.map_or(size, |(a, b)| b - a + 1);
    let tracker = TrafficTracker::new(state.db.clone(), state.config.traffic.clone());
    let reservation = async {
        match (user, visitor) {
            (None, Some(visitor)) => tracker.reserve_visitor(visitor, length).await,
            _ => tracker.reserve(user, length).await,
        }
    };
    let action = tokio::time::timeout(Duration::from_secs(10), reservation)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|e| {
            tracing::error!(error=%e,"Traffic reservation failed");
            StatusCode::SERVICE_UNAVAILABLE
        })?;
    if matches!(action, LimitAction::BlockAll | LimitAction::BlockNew) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if action == LimitAction::Warning {
        tracing::warn!("Traffic warning threshold reached");
    }
    let s3_range = range.map(|(a, b)| format!("bytes={a}-{b}"));
    let object = tokio::time::timeout(
        Duration::from_secs(30),
        state.s3.get_object(key, s3_range.as_deref()),
    )
    .await
    .map_err(|_| StatusCode::GATEWAY_TIMEOUT)??;
    if object.content_length().and_then(|n| u64::try_from(n).ok()) != Some(length) {
        return Err(StatusCode::BAD_GATEWAY);
    }
    if let Some((a, b)) = range {
        let expected = format!("bytes {a}-{b}/{size}");
        if object.content_range() != Some(expected.as_str()) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, expected);
    } else if object.content_range().is_some() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let throttled = action == LimitAction::Throttle;
    // Holding the permit in the stream releases it on completion, failure or disconnect.
    let stream = futures_util::stream::try_unfold(
        (object.body, permit, length),
        move |(mut body, permit, remaining)| async move {
            let next = tokio::time::timeout(Duration::from_secs(30), body.next())
                .await
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "S3 stream timeout")
                })?;
            match next {
                Some(Ok(chunk)) => {
                    let left = remaining.checked_sub(chunk.len() as u64).ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "S3 response exceeded reserved length",
                        )
                    })?;
                    if throttled {
                        tokio::time::sleep(Duration::from_secs_f64(
                            chunk.len() as f64 / (2.0 * 1024.0 * 1024.0),
                        ))
                        .await;
                    }
                    Ok(Some((chunk, (body, permit, left))))
                }
                Some(Err(e)) => Err(std::io::Error::other(e.to_string())),
                None if remaining == 0 => Ok(None),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "S3 response truncated",
                )),
            }
        },
    );
    response
        .header(header::CONTENT_LENGTH, length)
        .header("X-Traffic-Action", format!("{action:?}"))
        .body(Body::from_stream(stream))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn handle_media_info(
    Path(key): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<MediaInfoResponse>, StatusCode> {
    if !super::cdn::is_allowed_key(&key) {
        return Err(StatusCode::NOT_FOUND);
    }
    let (size, content_type) =
        tokio::time::timeout(Duration::from_secs(20), state.s3.head_object(&key))
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
            .map_err(|_| StatusCode::BAD_GATEWAY)?
            .ok_or(StatusCode::NOT_FOUND)?;
    // A raw CDN URL cannot authorize mutable media.
    let cdn_url = String::new();
    Ok(Json(MediaInfoResponse {
        key,
        cdn_url,
        size,
        content_type,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn byte_ranges() {
        for (r, expected) in [
            ("bytes=0-9", Some((0, 9))),
            ("bytes=90-", Some((90, 99))),
            ("bytes=-10", Some((90, 99))),
            ("bytes=-999", Some((0, 99))),
            ("bytes=99-200", Some((99, 99))),
            ("bytes=100-", None),
            ("bytes=8-2", None),
            ("bytes=-0", None),
            ("bytes=1-2,4-5", None),
            ("bytes=+1-2", None),
        ] {
            assert_eq!(resolve_range(r, 100), expected);
        }
        assert_eq!(resolve_range("bytes=0-1", 0), None);
    }
}

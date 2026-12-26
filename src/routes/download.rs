use crate::{
    slots::PerUserSlots,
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
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::Serialize;
use std::{
    io::{Error, ErrorKind},
    time::Duration,
};
use tracing::Instrument;
use uuid::Uuid;

static DOWNLOAD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(128);
/// Holgado: una página pide muchas fotos a la vez, y los visitantes de una misma
/// red comparten identificador.
static USER_DOWNLOADS: PerUserSlots = PerUserSlots::new(32);
const USER_SLOT_WAIT: Duration = Duration::from_secs(5);
/// Lo que puede pasar un cliente sin leer nada (un vídeo en pausa) antes de
/// perder la plaza. El navegador pide el resto con `Range` al continuar.
const CLIENT_STALL: Duration = Duration::from_secs(60);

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
    let user_permit = match user.or(visitor) {
        Some(id) => Some(
            USER_DOWNLOADS
                .acquire(id, USER_SLOT_WAIT)
                .await
                .ok_or(StatusCode::TOO_MANY_REQUESTS)?,
        ),
        None => None,
    };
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
    if let Some(status) = action.refusal() {
        return Err(status);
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
    let source = futures_util::stream::unfold(object.body, |mut body| async {
        let chunk = body.next().await?;
        Some((chunk.map_err(std::io::Error::other), body))
    });
    let stream = deliver(source, (permit, user_permit), length, throttled);
    response
        .header(header::CONTENT_LENGTH, length)
        .header("X-Traffic-Action", format!("{action:?}"))
        .body(Body::from_stream(stream))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Passes `source` to the client and holds `permits` until it ends, fails, or the
/// client leaves or stops reading. A task does it because the server does not
/// poll the body of a stalled client, so no timeout in the body would ever fire.
fn deliver<P: Send + 'static>(
    source: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    permits: P,
    length: u64,
    throttled: bool,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let task = async move {
        let _permits = permits;
        let mut source = std::pin::pin!(source);
        let pump = async {
            let mut remaining = length;
            loop {
                let item = match tokio::time::timeout(Duration::from_secs(30), source.next()).await
                {
                    Err(_) => Err(Error::new(ErrorKind::TimedOut, "S3 stream timeout")),
                    Ok(None) if remaining == 0 => return,
                    Ok(None) => Err(Error::new(
                        ErrorKind::UnexpectedEof,
                        "S3 response truncated",
                    )),
                    Ok(Some(Err(error))) => Err(error),
                    Ok(Some(Ok(chunk))) => match remaining.checked_sub(chunk.len() as u64) {
                        Some(left) => {
                            remaining = left;
                            Ok(chunk)
                        }
                        None => Err(Error::new(
                            ErrorKind::InvalidData,
                            "S3 response exceeded reserved length",
                        )),
                    },
                };
                if let (true, Ok(chunk)) = (throttled, &item) {
                    tokio::time::sleep(Duration::from_secs_f64(
                        chunk.len() as f64 / (2.0 * 1024.0 * 1024.0),
                    ))
                    .await;
                }
                let failed = item.is_err();
                match tokio::time::timeout(CLIENT_STALL, tx.send(item)).await {
                    Ok(Ok(())) if !failed => {}
                    Ok(_) => return,
                    Err(_) => {
                        tracing::info!("download dropped: the client stopped reading");
                        return;
                    }
                }
            }
        };
        tokio::select! {
            () = pump => {}
            () = tx.closed() => {}
        }
    };
    tokio::spawn(task.in_current_span());

    // A stream cut short must end in an error, never as a complete body.
    futures_util::stream::unfold((rx, length), |(mut rx, left)| async move {
        match rx.recv().await {
            Some(Ok(chunk)) => {
                let left = left.saturating_sub(chunk.len() as u64);
                Some((Ok(chunk), (rx, left)))
            }
            Some(Err(error)) => Some((Err(error), (rx, 0))),
            None if left > 0 => Some((
                Err(Error::new(ErrorKind::TimedOut, "client stopped reading")),
                (rx, 0),
            )),
            None => None,
        }
    })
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
    use std::sync::Arc;

    /// Diez trozos de 10 bytes, una plaza ocupada y la respuesta.
    fn delivery(length: u64) -> (Arc<()>, impl Stream<Item = std::io::Result<Bytes>>) {
        let slot = Arc::new(());
        let source = futures_util::stream::iter((0..10).map(|_| Ok(Bytes::from_static(&[7; 10]))));
        let stream = deliver(source, slot.clone(), length, false);
        (slot, stream)
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_loses_its_slot() {
        let (slot, stream) = delivery(100);
        let mut stream = std::pin::pin!(stream);
        assert!(stream.next().await.unwrap().is_ok());
        tokio::time::sleep(CLIENT_STALL - Duration::from_secs(1)).await;
        assert_eq!(Arc::strong_count(&slot), 2);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(Arc::strong_count(&slot), 1);
        // Lo que faltaba se da por cortado, no por completo.
        let rest: Vec<_> = stream.collect().await;
        assert!(rest.last().unwrap().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn deliveries_end_complete_cut_or_abandoned() {
        let (slot, stream) = delivery(100);
        let all: Vec<_> = stream.collect().await;
        assert_eq!(
            all.into_iter().map(|c| c.unwrap().len()).sum::<usize>(),
            100
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(Arc::strong_count(&slot), 1);
        for wrong_length in [99, 101] {
            let all: Vec<_> = delivery(wrong_length).1.collect().await;
            assert_eq!(all.iter().filter(|c| c.is_err()).count(), 1);
        }
        let (slot, stream) = delivery(100);
        drop(stream);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(Arc::strong_count(&slot), 1);
    }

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

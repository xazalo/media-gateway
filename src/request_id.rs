//! `x-request-id`: el mismo identificador en los logs y en
//! la respuesta, para seguir una petición entre servicios.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument;

pub const HEADER: HeaderName = HeaderName::from_static("x-request-id");

/// El id recibido, o uno nuevo si falta o no es válido: no se escribe en los
/// logs cualquier texto que llegue en la cabecera.
fn resolve(headers: &HeaderMap) -> HeaderValue {
    headers
        .get(&HEADER)
        .filter(|value| {
            let id = value.as_bytes();
            (1..=64).contains(&id.len())
                && id
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .cloned()
        .unwrap_or_else(|| {
            HeaderValue::from_str(&uuid::Uuid::now_v7().to_string()).expect("uuid is ASCII")
        })
}

/// Capa exterior. El span lleva solo la ruta, nunca la query.
pub async fn middleware(mut req: Request<Body>, next: Next) -> Response {
    let id = resolve(req.headers());
    let span = tracing::info_span!(
        "http_request",
        method = %req.method(),
        path = %req.uri().path(),
        request_id = id.to_str().unwrap_or_default(),
    );
    req.headers_mut().insert(HEADER, id.clone());

    async move {
        let mut response = next.run(req).await;
        if response.status().is_server_error() {
            tracing::error!(status = response.status().as_u16(), "request failed");
        }
        response.headers_mut().insert(HEADER, id);
        response
    }
    .instrument(span)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(raw: Option<&str>) -> String {
        let mut headers = HeaderMap::new();
        if let Some(raw) = raw {
            headers.insert(HEADER, raw.parse().unwrap());
        }
        resolve(&headers).to_str().unwrap().to_owned()
    }

    #[test]
    fn a_valid_id_is_kept() {
        assert_eq!(resolved(Some("trace-1_a")), "trace-1_a");
    }

    #[test]
    fn a_missing_or_suspicious_id_is_replaced() {
        let long = "a".repeat(65);
        for raw in [None, Some(""), Some("a b"), Some("x\"y"), Some(&long)] {
            assert!(
                uuid::Uuid::parse_str(&resolved(raw)).is_ok(),
                "{raw:?} should be replaced"
            );
        }
    }
}

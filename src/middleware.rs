use axum::{
    extract::{ConnectInfo, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::net::SocketAddr;

use crate::AppState;

pub async fn rate_limit(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    // Authenticated Bunny origin pulls must not be throttled by a per-IP
    // bucket: many PoPs share few IPs and X-Forwarded-For is not trustworthy
    // here. The CDN route already requires the shared origin key.
    if should_bypass_rate_limit(
        req.uri().path(),
        req.headers(),
        state.config.bunny_origin_key.as_deref(),
    ) {
        return next.run(req).await;
    }

    let client_ip = extract_client_ip(&req);

    if let Some(ip) = &client_ip {
        let allowed = state
            .redis
            .check_ip_rate_limit(ip, state.config.traffic.max_requests_per_hour)
            .await
            .unwrap_or(true);

        if !allowed {
            tracing::warn!("Rate limit exceeded for IP: {}", ip);
            return (
                StatusCode::TOO_MANY_REQUESTS,
                "rate limit exceeded, try again later",
            )
                .into_response();
        }
    }

    if let Some(ip) = client_ip {
        req.extensions_mut().insert(ClientIp(ip));
    }
    next.run(req).await
}

/// Sólo las peticiones de origen autenticadas se saltan el límite por IP.
pub(crate) fn should_bypass_rate_limit(
    path: &str,
    headers: &http::HeaderMap,
    origin_key: Option<&str>,
) -> bool {
    path.starts_with("/cdn/") && crate::auth::origin_key_matches(headers, origin_key).is_ok()
}

#[derive(Debug, Clone)]
pub struct ClientIp(pub String);

fn extract_client_ip(req: &Request) -> Option<String> {
    req.headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or(s).trim().to_string())
        .or_else(|| {
            req.headers()
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
        })
        .or_else(|| {
            req.extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip().to_string())
        })
}

#[cfg(test)]
mod tests {
    use super::should_bypass_rate_limit;
    use axum::http::HeaderMap;

    #[test]
    fn only_authenticated_cdn_pulls_bypass_rate_limit() {
        let mut headers = HeaderMap::new();
        assert!(!should_bypass_rate_limit(
            "/cdn/x",
            &headers,
            Some("s3cret")
        ));
        headers.insert("X-CDN-Origin-Key", "wrong".parse().unwrap());
        assert!(!should_bypass_rate_limit(
            "/cdn/x",
            &headers,
            Some("s3cret")
        ));
        headers.insert("X-CDN-Origin-Key", "s3cret".parse().unwrap());
        assert!(should_bypass_rate_limit("/cdn/x", &headers, Some("s3cret")));
        assert!(!should_bypass_rate_limit("/cdn/x", &headers, None));
        assert!(!should_bypass_rate_limit(
            "/media/x",
            &headers,
            Some("s3cret")
        ));
        assert!(!should_bypass_rate_limit(
            "/admin/traffic/stats",
            &headers,
            Some("s3cret")
        ));
    }
}

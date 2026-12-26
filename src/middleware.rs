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
    if state.config.bunny_edge_auth_confirmed
        && should_bypass_rate_limit(
            req.uri().path(),
            req.headers(),
            state.config.bunny_origin_key.as_deref(),
        )
    {
        return next.run(req).await;
    }

    if matches!(
        req.uri().path(),
        "/health" | "/health/live" | "/health/ready"
    ) {
        return next.run(req).await;
    }
    let path = req.uri().path();
    if (path.starts_with("/internal/")
        || path.starts_with("/media-info/")
        || path.starts_with("/media/") && path != "/media/upload"
        || path.starts_with("/admin/"))
        && req
            .headers()
            .get("X-API-Key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|key| {
                !state.config.media_gateway_api_key.trim().is_empty()
                    && crate::auth::constant_time_eq(key, &state.config.media_gateway_api_key)
            })
    {
        return next.run(req).await;
    }
    let client_ip = extract_client_ip(&req, &state.config.trusted_proxy_ips);

    if let Some(ip) = &client_ip {
        let allowed = match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state
                .redis
                .check_ip_rate_limit(ip, state.config.traffic.max_requests_per_hour),
        )
        .await
        {
            Ok(Ok(value)) => value,
            _ => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };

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

fn extract_client_ip(req: &Request, trusted: &[ipnet::IpNet]) -> Option<String> {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()?
        .0
        .ip()
        .to_canonical();
    // Only explicitly trusted immediate proxies may set X-Real-IP. They MUST
    // overwrite it, not forward arbitrary client input. X-Forwarded-For ignored.
    if trusted.iter().any(|net| net.contains(&peer)) {
        if let Some(ip) = req
            .headers()
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<std::net::IpAddr>().ok())
        {
            return Some(ip.to_string());
        }
    }
    Some(peer.to_string())
}

#[cfg(test)]
mod tests {
    use super::{extract_client_ip, should_bypass_rate_limit};
    use axum::http::HeaderMap;

    #[test]
    fn ignores_spoofed_forwarded_ip() {
        let mut req = axum::http::Request::builder()
            .header("x-real-ip", "203.0.113.8")
            .header("x-forwarded-for", "203.0.113.9")
            .body(axum::body::Body::empty())
            .unwrap();
        let peer: std::net::SocketAddr = "192.0.2.10:12345".parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        assert_eq!(extract_client_ip(&req, &[]).as_deref(), Some("192.0.2.10"));
        assert_eq!(
            extract_client_ip(&req, &["10.0.0.0/8".parse().unwrap()]).as_deref(),
            Some("192.0.2.10")
        );
        assert_eq!(
            extract_client_ip(&req, &["192.0.2.0/24".parse().unwrap()]).as_deref(),
            Some("203.0.113.8")
        );
    }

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

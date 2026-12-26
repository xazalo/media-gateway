use axum::{
    extract::{FromRequestParts, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{decode, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::AppState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserClaims {
    pub sub: Uuid,
    pub jti: Uuid,
    pub token_version: i32,
    pub exp: usize,
}

#[derive(Debug, Clone)]
pub struct AuthUser {
    pub id: Uuid,
}

impl AuthUser {
    fn verify_token(token: &str, secret: &str) -> Result<UserClaims, AuthError> {
        let data = decode::<UserClaims>(
            token,
            &DecodingKey::from_secret(secret.as_bytes()),
            &Validation::default(),
        )
        .map_err(|e| {
            tracing::warn!("JWT validation failed: {}", e);
            AuthError::InvalidToken
        })?;
        Ok(data.claims)
    }
}

#[derive(Debug)]
pub enum AuthError {
    MissingToken,
    InvalidToken,
    /// The backend authenticated the user but denied the upload (e.g. the
    /// email is not verified). Kept apart from `InvalidToken` so callers can
    /// tell "bad credentials" (401) from "account not allowed" (403).
    Forbidden,
    TokenExpired,
    RateLimited,
    Unavailable,
    PreconditionRequired,
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        match self {
            AuthError::MissingToken => {
                (StatusCode::UNAUTHORIZED, "missing authentication token").into_response()
            }
            AuthError::InvalidToken => {
                (StatusCode::UNAUTHORIZED, "invalid authentication token").into_response()
            }
            AuthError::Forbidden => {
                (StatusCode::FORBIDDEN, "email verification required").into_response()
            }
            AuthError::RateLimited => StatusCode::TOO_MANY_REQUESTS.into_response(),
            AuthError::PreconditionRequired => StatusCode::PRECONDITION_REQUIRED.into_response(),
            AuthError::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            AuthError::TokenExpired => (StatusCode::UNAUTHORIZED, "token expired").into_response(),
        }
    }
}

pub async fn auth_required(
    State(state): State<AppState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Result<Response, AuthError> {
    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(AuthError::MissingToken)?;

    let token = auth_header
        .strip_prefix("Bearer ")
        .ok_or(AuthError::MissingToken)?;

    let claims = AuthUser::verify_token(token, &state.config.jwt_secret)?;

    match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        state.redis.check_hourly_rate_limit(
            &format!("user:{}", claims.sub),
            state.config.traffic.max_requests_per_hour,
        ),
    )
    .await
    {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return Err(AuthError::RateLimited),
        _ => return Err(AuthError::Unavailable),
    }
    // Fail closed on network errors and enforce live backend policy on every upload.
    #[derive(Deserialize)]
    struct Validated {
        user_id: Uuid,
    }
    let request = backend_http()
        .post(format!(
            "{}/internal/auth/validate-upload",
            state.config.backend_internal_url
        ))
        .header("X-API-Key", &state.config.media_gateway_api_key)
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(10));
    let response = with_request_id(request, req.headers())
        .send()
        .await
        .map_err(|_| AuthError::Unavailable)?;
    match response.status() {
        StatusCode::OK => {}
        // Fail closed on every denial; 401 (bad/revoked token) and 403
        // (backend policy, e.g. unverified email) are distinct outcomes.
        StatusCode::UNAUTHORIZED => return Err(AuthError::InvalidToken),
        StatusCode::FORBIDDEN => return Err(AuthError::Forbidden),
        StatusCode::PRECONDITION_REQUIRED => return Err(AuthError::PreconditionRequired),
        StatusCode::TOO_MANY_REQUESTS => return Err(AuthError::RateLimited),
        _ => return Err(AuthError::Unavailable),
    }
    let validated: Validated = response.json().await.map_err(|_| AuthError::Unavailable)?;
    if validated.user_id != claims.sub {
        return Err(AuthError::InvalidToken);
    }
    req.extensions_mut().insert(AuthUser {
        id: validated.user_id,
    });
    Ok(next.run(req).await)
}

/// Carries the `x-request-id`, so both services log the upload under one id.
fn with_request_id(
    request: reqwest::RequestBuilder,
    headers: &http::HeaderMap,
) -> reqwest::RequestBuilder {
    match headers.get(crate::request_id::HEADER) {
        Some(id) => request.header(crate::request_id::HEADER, id),
        None => request,
    }
}

pub(crate) fn backend_http() -> &'static reqwest::Client {
    static HTTP: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("backend HTTP client")
    })
}

impl<S> FromRequestParts<S> for AuthUser
where
    S: Send + Sync,
{
    type Rejection = AuthError;

    fn from_request_parts<'life0, 'life1, 'async_trait>(
        parts: &'life0 mut http::request::Parts,
        _state: &'life1 S,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self, Self::Rejection>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            parts
                .extensions
                .get::<AuthUser>()
                .cloned()
                .ok_or(AuthError::MissingToken)
        })
    }
}

/// Compares two ASCII strings without early-exit on the first differing byte.
/// The length itself is not secret, so comparing lengths first is fine.
pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Internal API key authentication for backend-to-media-gateway communication.
/// Used for endpoints that should only be accessible from the backend (not public).
pub async fn internal_api_key_auth(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Result<Response, AuthError> {
    let api_key = req
        .headers()
        .get("X-API-Key")
        .and_then(|v| v.to_str().ok())
        .ok_or(AuthError::MissingToken)?;

    if state.config.media_gateway_api_key.trim().is_empty()
        || !constant_time_eq(api_key, &state.config.media_gateway_api_key)
    {
        return Err(AuthError::InvalidToken);
    }

    Ok(next.run(req).await)
}

/// Pure check behind [`cdn_origin_key_auth`] (unit-testable without AppState).
pub(crate) fn origin_key_matches(
    headers: &http::HeaderMap,
    expected: Option<&str>,
) -> Result<(), StatusCode> {
    let expected = expected
        .filter(|v| !v.trim().is_empty())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let provided = headers
        .get("X-CDN-Origin-Key")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;
    if constant_time_eq(provided, expected) {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

/// Origin-pull authentication for the Bunny CDN `/cdn/*` routes.
///
/// Bunny sends `X-CDN-Origin-Key` on every pull. Without a configured secret
/// the origin is disabled entirely (503), never public (audit R6).
pub async fn cdn_origin_key_auth(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if !state.config.bunny_edge_auth_confirmed {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    origin_key_matches(req.headers(), state.config.bunny_origin_key.as_deref())?;
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::{constant_time_eq, origin_key_matches, with_request_id};
    use axum::http::{HeaderMap, StatusCode};

    #[test]
    fn upload_validation_carries_the_request_id() {
        let mut headers = HeaderMap::new();
        let build = |headers: &HeaderMap| {
            with_request_id(super::backend_http().post("http://backend/x"), headers)
                .build()
                .unwrap()
        };
        assert!(!build(&headers).headers().contains_key("x-request-id"));
        headers.insert("x-request-id", "trace-1".parse().unwrap());
        assert_eq!(build(&headers).headers()["x-request-id"], "trace-1");
    }

    #[test]
    fn api_key_comparison_is_exact() {
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "secreT"));
        assert!(!constant_time_eq("secret", "secret-longer"));
        assert!(!constant_time_eq("", "secret"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn origin_is_disabled_without_a_configured_key() {
        let headers = HeaderMap::new();
        assert_eq!(
            origin_key_matches(&headers, None).unwrap_err(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            origin_key_matches(&headers, Some("")).unwrap_err(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn origin_requires_the_exact_secret_header() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            origin_key_matches(&headers, Some("s3cret")).unwrap_err(),
            StatusCode::FORBIDDEN
        );
        headers.insert("X-CDN-Origin-Key", "wrong".parse().unwrap());
        assert_eq!(
            origin_key_matches(&headers, Some("s3cret")).unwrap_err(),
            StatusCode::FORBIDDEN
        );
        headers.insert("X-CDN-Origin-Key", "s3cret".parse().unwrap());
        assert!(origin_key_matches(&headers, Some("s3cret")).is_ok());
    }
}

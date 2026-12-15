//! HTTP-level tests for the CDN origin middleware (audit T5/T11).
//!
//! These exercise the real axum router layers without any external service:
//! `Database::new_lazy` opens no connection, `RedisClient::new` only parses the
//! URL, and `S3Client::new` only builds a client. The handlers themselves are
//! not invoked (they would need S3/Redis), only the auth/rate-limit chain.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware;
use axum::routing::get;
use axum::Router;
use tower::ServiceExt;

use media_gateway::{
    auth,
    config::{Config, S3Config, TrafficLimits, VideoConfig},
    db::Database,
    middleware as mw,
    redis::RedisClient,
    storage::S3Client,
    AppState,
};

async fn state(origin_key: Option<&str>) -> AppState {
    let config = Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        database_url: "postgres://test:test@localhost/test".to_string(),
        redis_url: "redis://127.0.0.1:1".to_string(),
        jwt_secret: "test-secret".to_string(),
        media_gateway_api_key: "test-api-key".to_string(),
        backend_internal_url: "http://backend:3000".to_string(),
        s3: S3Config {
            endpoint: "https://invalid.example.invalid".to_string(),
            bucket: "test-bucket".to_string(),
            region: "fsn1".to_string(),
            access_key: "key".to_string(),
            secret_key: "secret".to_string(),
        },
        bunny_cdn_url: "https://test.b-cdn.net".to_string(),
        bunny_edge_auth_confirmed: true,
        trusted_proxy_ips: vec![],
        bunny_origin_key: origin_key.map(str::to_string),
        bunny_api_key: None,
        traffic: TrafficLimits {
            max_daily_bytes: 1_000_000,
            max_monthly_bytes: 10_000_000,
            max_daily_downloads: 1000,
            max_user_daily_bytes: 100_000,
            max_user_daily_downloads: 100,
            max_requests_per_hour: 0, // any consulted bucket would refuse
        },
        video: VideoConfig {
            enabled: false,
            max_upload_size: 60_000_000,
            qualities: vec![],
        },
    };
    AppState {
        db: Database::new_lazy(&config.database_url).unwrap(),
        redis: RedisClient::new_lazy(&config.redis_url).unwrap(),
        s3: S3Client::new(
            &config.s3.endpoint,
            &config.s3.region,
            &config.s3.access_key,
            &config.s3.secret_key,
            &config.s3.bucket,
            &config.bunny_cdn_url,
        )
        .unwrap(),
        config,
    }
}

fn router(state: AppState) -> Router {
    // Origin-key protection only on the CDN route, like main.rs.
    let cdn = Router::new()
        .route("/cdn/*key", get(|| async { "ok" }))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::cdn_origin_key_auth,
        ));
    let other = Router::new().route("/media/*key", get(|| async { "ok" }));

    Router::new()
        .merge(cdn)
        .merge(other)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            mw::rate_limit,
        ))
        .with_state(state)
}

async fn get_path(state: AppState, path: &str, key: Option<&str>) -> StatusCode {
    let mut req = Request::builder().uri(path).body(Body::empty()).unwrap();
    if let Some(key) = key {
        req.headers_mut()
            .insert("X-CDN-Origin-Key", key.parse().unwrap());
    }
    router(state).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn origin_requires_the_shared_key() {
    let state = state(Some("s3cret")).await;
    assert_eq!(
        get_path(state.clone(), "/cdn/uploads/1/x.jpg", None).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_path(state.clone(), "/cdn/uploads/1/x.jpg", Some("wrong")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_path(state, "/cdn/uploads/1/x.jpg", Some("s3cret")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn origin_is_disabled_without_a_configured_key() {
    assert_eq!(
        get_path(state(None).await, "/cdn/uploads/1/x.jpg", Some("s3cret")).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn origin_protection_does_not_leak_to_other_routes() {
    assert_eq!(
        get_path(state(Some("s3cret")).await, "/media/uploads/1/x.jpg", None).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn shared_key_does_not_enable_unconfirmed_edge() {
    let mut s = state(Some("s3cret")).await;
    s.config.bunny_edge_auth_confirmed = false;
    assert_eq!(
        get_path(s, "/cdn/uploads/1/x.jpg", Some("s3cret")).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn real_cdn_handler_denies_mutable_media_even_with_origin_key() {
    let state = state(Some("origin-secret")).await;
    let app = Router::new()
        .route(
            "/cdn/*key",
            get(media_gateway::routes::cdn::handle_cdn_download),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::cdn_origin_key_auth,
        ))
        .with_state(state);
    let request = Request::builder()
        .uri("/cdn/uploads/1/test.jpg")
        .header("X-CDN-Origin-Key", "origin-secret")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

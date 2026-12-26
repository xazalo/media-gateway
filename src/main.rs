use anyhow::Result;
use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    middleware,
    routing::{delete, get, post},
    Router,
};
use dotenvy::dotenv;
use media_gateway::{
    auth, config::Config, db::Database, middleware as mw, redis::RedisClient, routes,
    storage::S3Client, AppState,
};
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();

    init_tracing();

    tracing::info!("Starting media-gateway service");

    let config = Config::from_env()?;
    let host = config.host.clone();
    let port = config.port;
    tracing::info!("Loaded configuration");

    let db = Database::new(&config.database_url).await?;
    tracing::info!("Connected to PostgreSQL");

    let redis = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        RedisClient::new(&config.redis_url),
    )
    .await??;
    tracing::info!("Connected to Redis");

    let s3 = S3Client::new(
        &config.s3.endpoint,
        &config.s3.region,
        &config.s3.access_key,
        &config.s3.secret_key,
        &config.s3.bucket,
        &config.bunny_cdn_url,
    )?;
    tracing::info!("Initialized S3 client");

    db.run_migrations().await?;
    tracing::info!("Database migrations complete");

    let state = AppState {
        db,
        redis,
        s3,
        config,
    };

    media_gateway::reconciliation::spawn(state.clone());
    media_gateway::traffic::spawn_cleanup(state.db.clone());

    let upload_router = Router::new()
        .route("/media/upload", post(routes::upload::handle_upload))
        .layer(DefaultBodyLimit::max(routes::upload::body_limit(
            state.config.video.max_upload_size,
        )))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::auth_required,
        ));

    // axum 0.7: el catch-all es '*key' (en 0.8 sería '{*key}'). El key
    // generado lleva barras (uploads/{ts}/{uuid}.{ext}); con ':key' o el
    // literal '{key}' de antes, esta ruta jamás casaba nada => 404.
    // [SEGURIDAD] Nunca exponer sin la API key interna: antes usaba
    // `optional_auth` y cualquiera que conociera la key descargaba el objeto.
    let download_router = Router::new()
        .route("/media/*key", get(routes::download::handle_download))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::internal_api_key_auth,
        ));

    let internal_router = Router::new()
        .route(
            "/internal/media/*key",
            get(routes::internal::handle_internal_download),
        )
        .route(
            "/internal/uploads/*key",
            get(routes::internal::handle_upload_owner),
        )
        .route(
            "/internal/media/*key",
            delete(routes::cdn::handle_internal_delete),
        )
        .route("/internal/purge", post(routes::cdn::handle_internal_purge))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::internal_api_key_auth,
        ));

    // Retired direct delivery route; no mutable media is served from it.
    // Keep the route and secret middleware for an explicit fail-closed response.
    let cdn_router = Router::new()
        .route("/cdn/*key", get(routes::cdn::handle_cdn_download))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::cdn_origin_key_auth,
        ));

    // El sufijo '/info' es inalcanzable con keys de varias barras, así que
    // pasa a prefijo propio. También bajo API key: antes no tenía ninguna.
    let info_router = Router::new()
        .route("/media-info/*key", get(routes::download::handle_media_info))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::internal_api_key_auth,
        ));

    // Reset de contadores = operación destructiva: solo desde el backend.
    let admin_router = Router::new()
        .route(
            "/admin/traffic/stats",
            get(routes::admin::handle_traffic_stats),
        )
        .route(
            "/admin/traffic/reset",
            post(routes::admin::handle_reset_counters),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::internal_api_key_auth,
        ));

    let app = Router::new()
        .route("/health", get(health_check))
        .route("/health/live", get(health_check))
        .route("/health/ready", get(readiness_check))
        .merge(upload_router)
        .merge(download_router)
        .merge(internal_router)
        .merge(cdn_router)
        .merge(info_router)
        .merge(admin_router)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            mw::rate_limit,
        ))
        .layer(middleware::from_fn(media_gateway::drain::middleware))
        .layer(middleware::from_fn(media_gateway::request_id::middleware))
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", host, port)
        .parse()
        .expect("Invalid address");
    tracing::info!("Listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    // `into_make_service_with_connect_info` inyecta `ConnectInfo<SocketAddr>`
    // en cada request; sin esto el middleware de rate-limit no ve la IP del
    // cliente en acceso directo (solo funcionaba detrás de Traefik, que
    // aporta `x-forwarded-for`).
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    // Deja terminar las subidas en curso. Quien pone el tope es el
    // `stop_grace_period` del compose.
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    Ok(())
}

/// `LOG_FORMAT=json`: un objeto JSON por línea, para filtrar por campos en Loki.
fn init_tracing() {
    let builder = tracing_subscriber::fmt().with_env_filter(
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    );
    if std::env::var("LOG_FORMAT").is_ok_and(|format| format == "json") {
        builder.json().init();
    } else {
        builder.init();
    }
}

/// Se resuelve con Ctrl+C o SIGTERM (lo que envía Docker al parar).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received, draining connections");
}

async fn health_check() -> &'static str {
    "OK"
}

async fn readiness_check(State(state): State<AppState>) -> StatusCode {
    let checks = async { tokio::try_join!(state.db.ping(), state.redis.ping(), state.s3.ping()) };
    match tokio::time::timeout(std::time::Duration::from_secs(5), checks).await {
        Ok(Ok(_)) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

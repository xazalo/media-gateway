use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub database_url: String,
    pub redis_url: String,
    pub jwt_secret: String,
    pub media_gateway_api_key: String,
    pub backend_internal_url: String,
    pub s3: S3Config,
    pub bunny_cdn_url: String,
    pub bunny_edge_auth_confirmed: bool,
    /// Redes o IPs cuyo `X-Real-IP` se cree.
    pub trusted_proxy_ips: Vec<ipnet::IpNet>,
    /// Shared secret Bunny sends in `X-CDN-Origin-Key` on every origin pull.
    /// `None` ⇒ the `/cdn/*` origin is disabled (fail-closed), see T8/T11.
    pub bunny_origin_key: Option<String>,
    /// Management API key for cache purges (`POST /internal/purge`).
    /// `None` ⇒ purge calls return 503 instead of silently doing nothing.
    pub bunny_api_key: Option<String>,
    pub traffic: TrafficLimits,
    pub video: VideoConfig,
}

#[derive(Debug, Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Debug, Clone)]
pub struct TrafficLimits {
    pub max_daily_bytes: u64,
    pub max_monthly_bytes: u64,
    pub max_daily_downloads: u64,
    pub max_user_daily_bytes: u64,
    pub max_user_daily_downloads: u64,
    pub max_requests_per_hour: u32,
}

#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub enabled: bool,
    pub max_upload_size: u64,
    pub qualities: Vec<String>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let mut errors = Vec::new();

        let host = match std::env::var("HOST") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => {
                errors.push("HOST is missing or empty");
                String::new()
            }
        };

        let port = match std::env::var("PORT") {
            Ok(v) if !v.trim().is_empty() => v.parse().context("Invalid PORT")?,
            _ => {
                errors.push("PORT is missing or empty");
                0
            }
        };

        let database_url = std::env::var("DATABASE_URL").context("DATABASE_URL is required")?;
        let redis_url = std::env::var("REDIS_URL").context("REDIS_URL is required")?;
        let jwt_secret =
            std::env::var("JWT_SECRET").context("JWT_SECRET is required (must match backend)")?;

        let media_gateway_api_key = std::env::var("MEDIA_GATEWAY_API_KEY")
            .context("MEDIA_GATEWAY_API_KEY is required (for internal backend communication)")?;

        let backend_internal_url =
            std::env::var("BACKEND_INTERNAL_URL").context("BACKEND_INTERNAL_URL is required")?;
        let backend_url =
            reqwest::Url::parse(&backend_internal_url).context("Invalid BACKEND_INTERNAL_URL")?;
        if !matches!(backend_url.scheme(), "http" | "https")
            || backend_url.host_str().is_none()
            || backend_url.query().is_some()
            || backend_url.fragment().is_some()
            || !backend_url.username().is_empty()
            || backend_url.password().is_some()
        {
            anyhow::bail!("BACKEND_INTERNAL_URL must be an HTTP(S) base URL without credentials, query or fragment");
        }
        let backend_internal_url = backend_internal_url.trim_end_matches('/').to_owned();
        let s3 = S3Config {
            endpoint: std::env::var("S3_ENDPOINT").context("S3_ENDPOINT is required")?,
            bucket: std::env::var("S3_BUCKET").context("S3_BUCKET is required")?,
            region: std::env::var("S3_REGION").context("S3_REGION is required")?,
            access_key: std::env::var("S3_ACCESS_KEY").context("S3_ACCESS_KEY is required")?,
            secret_key: std::env::var("S3_SECRET_KEY").context("S3_SECRET_KEY is required")?,
        };

        let bunny_cdn_url = std::env::var("BUNNY_CDN_URL").unwrap_or_default();
        let bunny_edge_auth_confirmed = std::env::var("BUNNY_EDGE_AUTH_CONFIRMED")
            .unwrap_or_else(|_| "false".into())
            .parse::<bool>()
            .context("Invalid BUNNY_EDGE_AUTH_CONFIRMED")?;
        let trusted_proxy_ips = std::env::var("TRUSTED_PROXY_IPS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| match raw.parse::<std::net::IpAddr>() {
                Ok(ip) => Ok(ip.into()),
                Err(_) => raw.parse::<ipnet::IpNet>(),
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Invalid TRUSTED_PROXY_IPS")?;

        // Optional at boot on purpose: T8/T11 fill them in Dokploy/OpenBao.
        // Without the origin key the CDN route refuses to serve anything, and
        // without the API key a purge fails loudly instead of being a no-op.
        let bunny_origin_key = std::env::var("BUNNY_ORIGIN_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let bunny_api_key = std::env::var("BUNNY_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty());

        let max_daily_bytes: u64 = match std::env::var("TRAFFIC_MAX_DAILY_BYTES") {
            Ok(v) if !v.trim().is_empty() => {
                v.parse().context("Invalid TRAFFIC_MAX_DAILY_BYTES")?
            }
            _ => {
                errors.push("TRAFFIC_MAX_DAILY_BYTES is missing or empty");
                0
            }
        };

        let max_monthly_bytes: u64 = match std::env::var("TRAFFIC_MAX_MONTHLY_BYTES") {
            Ok(v) if !v.trim().is_empty() => {
                v.parse().context("Invalid TRAFFIC_MAX_MONTHLY_BYTES")?
            }
            _ => {
                errors.push("TRAFFIC_MAX_MONTHLY_BYTES is missing or empty");
                0
            }
        };

        let max_daily_downloads: u64 = match std::env::var("TRAFFIC_MAX_DAILY_DOWNLOADS") {
            Ok(v) if !v.trim().is_empty() => {
                v.parse().context("Invalid TRAFFIC_MAX_DAILY_DOWNLOADS")?
            }
            _ => {
                errors.push("TRAFFIC_MAX_DAILY_DOWNLOADS is missing or empty");
                0
            }
        };

        let max_user_daily_bytes: u64 = match std::env::var("TRAFFIC_MAX_USER_DAILY_BYTES") {
            Ok(v) if !v.trim().is_empty() => {
                v.parse().context("Invalid TRAFFIC_MAX_USER_DAILY_BYTES")?
            }
            _ => {
                errors.push("TRAFFIC_MAX_USER_DAILY_BYTES is missing or empty");
                0
            }
        };

        let max_user_daily_downloads: u64 = match std::env::var("TRAFFIC_MAX_USER_DAILY_DOWNLOADS")
        {
            Ok(v) if !v.trim().is_empty() => v
                .parse()
                .context("Invalid TRAFFIC_MAX_USER_DAILY_DOWNLOADS")?,
            _ => {
                errors.push("TRAFFIC_MAX_USER_DAILY_DOWNLOADS is missing or empty");
                0
            }
        };

        let max_requests_per_hour = match std::env::var("TRAFFIC_MAX_REQUESTS_PER_HOUR") {
            Ok(v) if !v.trim().is_empty() => {
                v.parse().context("Invalid TRAFFIC_MAX_REQUESTS_PER_HOUR")?
            }
            _ => {
                errors.push("TRAFFIC_MAX_REQUESTS_PER_HOUR is missing or empty");
                0
            }
        };

        let video_enabled = match std::env::var("VIDEO_PROCESSING_ENABLED") {
            Ok(v) if !v.trim().is_empty() => {
                v.parse().context("Invalid VIDEO_PROCESSING_ENABLED")?
            }
            _ => {
                errors.push("VIDEO_PROCESSING_ENABLED is missing or empty");
                false
            }
        };

        let video_max_upload_size: u64 = match std::env::var("VIDEO_MAX_UPLOAD_SIZE") {
            Ok(v) if !v.trim().is_empty() => v.parse().context("Invalid VIDEO_MAX_UPLOAD_SIZE")?,
            _ => {
                errors.push("VIDEO_MAX_UPLOAD_SIZE is missing or empty");
                0
            }
        };

        let video_qualities = match std::env::var("VIDEO_QUALITIES") {
            Ok(v) if !v.trim().is_empty() => v.split(',').map(|s| s.trim().to_string()).collect(),
            _ => {
                errors.push("VIDEO_QUALITIES is missing or empty");
                Vec::new()
            }
        };

        // Antes que las demás comprobaciones: lo que falta vale 0 y daría un error
        // que no dice qué variable es.
        if !errors.is_empty() {
            eprintln!("\n❌ Configuration validation failed:");
            for err in &errors {
                eprintln!("  • {err}");
            }
            anyhow::bail!("Configuration validation failed: {}", errors.join("; "));
        }
        if jwt_secret.trim().len() < 32 || media_gateway_api_key.trim().len() < 32 {
            anyhow::bail!(
                "JWT_SECRET and MEDIA_GATEWAY_API_KEY must each contain at least 32 bytes"
            );
        }
        if [
            database_url.as_str(),
            redis_url.as_str(),
            s3.endpoint.as_str(),
            s3.bucket.as_str(),
            s3.region.as_str(),
            s3.access_key.as_str(),
            s3.secret_key.as_str(),
        ]
        .iter()
        .any(|v| v.trim().is_empty())
        {
            anyhow::bail!("Database, Redis and S3 configuration must not be empty");
        }
        if !bunny_cdn_url.is_empty() {
            let url = reqwest::Url::parse(&bunny_cdn_url).context("Invalid BUNNY_CDN_URL")?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                anyhow::bail!("BUNNY_CDN_URL must be an HTTPS base URL without credentials, query or fragment");
            }
        }
        // DELETE purges whenever there is a management key; without the URL the
        // purge can never succeed and the backend would retry it forever.
        if bunny_api_key.is_some() && bunny_cdn_url.is_empty() {
            anyhow::bail!("BUNNY_API_KEY requires BUNNY_CDN_URL");
        }
        if bunny_edge_auth_confirmed
            && (bunny_cdn_url.is_empty()
                || bunny_origin_key.as_deref().is_none_or(|v| v.len() < 32)
                || bunny_api_key.is_none())
        {
            anyhow::bail!("Enabled CDN requires URL, origin secret (32+ bytes) and management key");
        }
        if port == 0
            || max_daily_bytes == 0
            || max_monthly_bytes == 0
            || max_daily_downloads == 0
            || max_user_daily_bytes == 0
            || max_user_daily_downloads == 0
            || max_requests_per_hour == 0
            || [
                max_daily_bytes,
                max_monthly_bytes,
                max_daily_downloads,
                max_user_daily_bytes,
                max_user_daily_downloads,
            ]
            .iter()
            .any(|v| *v > i64::MAX as u64)
        {
            anyhow::bail!("Port and traffic limits must be positive and fit in BIGINT");
        }
        if !(1..=500 * 1024 * 1024).contains(&video_max_upload_size) {
            anyhow::bail!("VIDEO_MAX_UPLOAD_SIZE must be between 1 byte and 500 MiB");
        }
        if video_enabled {
            anyhow::bail!("VIDEO_PROCESSING_ENABLED=true is not implemented; set false");
        }

        Ok(Self {
            host,
            port,
            database_url,
            redis_url,
            jwt_secret,
            media_gateway_api_key,
            backend_internal_url,
            s3,
            bunny_cdn_url,
            bunny_edge_auth_confirmed,
            trusted_proxy_ips,
            bunny_origin_key,
            bunny_api_key,
            traffic: TrafficLimits {
                max_daily_bytes,
                max_monthly_bytes,
                max_daily_downloads,
                max_user_daily_bytes,
                max_user_daily_downloads,
                max_requests_per_hour,
            },
            video: VideoConfig {
                enabled: video_enabled,
                max_upload_size: video_max_upload_size,
                qualities: video_qualities,
            },
        })
    }
}

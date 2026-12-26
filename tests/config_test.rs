use media_gateway::{
    config::Config,
    routes::{cdn::is_allowed_key, upload::body_limit},
    storage::generate_key,
};

#[test]
fn actual_config_from_env() {
    // This test is the only environment-mutating test in this integration binary.
    let vars = [
        ("HOST", "127.0.0.1"),
        ("PORT", "3004"),
        ("DATABASE_URL", "postgres://test:test@localhost/test"),
        ("REDIS_URL", "redis://localhost:6379"),
        ("JWT_SECRET", "a-strong-enough-test-secret-1234567890"),
        (
            "MEDIA_GATEWAY_API_KEY",
            "another-strong-test-secret-1234567890",
        ),
        ("BACKEND_INTERNAL_URL", "http://backend:3000"),
        ("S3_ENDPOINT", "https://test.example.com"),
        ("S3_BUCKET", "test-bucket"),
        ("S3_REGION", "fsn1"),
        ("S3_ACCESS_KEY", "test-access"),
        ("S3_SECRET_KEY", "test-secret"),
        ("BUNNY_CDN_URL", ""),
        ("BUNNY_EDGE_AUTH_CONFIRMED", "false"),
        ("BUNNY_ORIGIN_KEY", ""),
        ("BUNNY_API_KEY", ""),
        ("TRUSTED_PROXY_IPS", ""),
        ("TRAFFIC_MAX_DAILY_BYTES", "100"),
        ("TRAFFIC_MAX_MONTHLY_BYTES", "1000"),
        ("TRAFFIC_MAX_DAILY_DOWNLOADS", "10"),
        ("TRAFFIC_MAX_USER_DAILY_BYTES", "50"),
        ("TRAFFIC_MAX_USER_DAILY_DOWNLOADS", "5"),
        ("TRAFFIC_MAX_REQUESTS_PER_HOUR", "20"),
        ("VIDEO_PROCESSING_ENABLED", "false"),
        ("VIDEO_MAX_UPLOAD_SIZE", "62914560"),
        ("VIDEO_QUALITIES", "360p,720p"),
    ];
    for (key, value) in vars {
        std::env::set_var(key, value);
    }
    let c = Config::from_env().expect("valid configuration");
    assert_eq!(c.port, 3004);
    assert_eq!(c.video.max_upload_size, 62914560);
    assert!(!c.bunny_edge_auth_confirmed);
    assert!(c.bunny_cdn_url.is_empty());
    std::env::set_var("BUNNY_API_KEY", "management-key");
    let error = Config::from_env().unwrap_err().to_string();
    assert!(error.contains("BUNNY_CDN_URL"), "{error}");
    std::env::set_var("BUNNY_CDN_URL", "https://test.b-cdn.net");
    assert!(Config::from_env().is_ok());
    std::env::set_var("BUNNY_API_KEY", "");
    std::env::set_var("BUNNY_CDN_URL", "");
    std::env::set_var("BUNNY_EDGE_AUTH_CONFIRMED", "true");
    assert!(Config::from_env().is_err());
    std::env::set_var("BUNNY_EDGE_AUTH_CONFIRMED", "false");
    std::env::set_var("VIDEO_MAX_UPLOAD_SIZE", "999999999");
    assert!(Config::from_env().is_err());
    std::env::set_var("VIDEO_MAX_UPLOAD_SIZE", "62914560");
    std::env::remove_var("TRAFFIC_MAX_DAILY_BYTES");
    let error = Config::from_env().unwrap_err().to_string();
    assert!(error.contains("TRAFFIC_MAX_DAILY_BYTES"), "{error}");
    std::env::set_var("TRAFFIC_MAX_DAILY_BYTES", "100");
    std::env::set_var("MEDIA_GATEWAY_API_KEY", "");
    assert!(Config::from_env().is_err());
}

#[test]
fn actual_key_generator() {
    for (mime, ext) in [
        ("image/jpeg", "jpg"),
        ("image/png", "png"),
        ("image/webp", "webp"),
        ("image/gif", "gif"),
        ("video/mp4", "mp4"),
        ("video/webm", "webm"),
        ("video/quicktime", "mov"),
        ("video/x-m4v", "m4v"),
        ("video/ogg", "ogv"),
    ] {
        let key = generate_key(mime).unwrap();
        assert!(is_allowed_key(&key));
        assert!(key.ends_with(&format!(".{ext}")));
        assert_ne!(key, generate_key(mime).unwrap());
        assert_eq!(key.split('/').count(), 3);
    }
    assert!(generate_key("image/svg+xml").is_none());
}

#[test]
fn multipart_limit_accounts_for_overhead() {
    assert_eq!(body_limit(60 * 1024 * 1024), 61 * 1024 * 1024);
    assert_eq!(body_limit(1), 16 * 1024 * 1024);
}

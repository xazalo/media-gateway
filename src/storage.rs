use anyhow::{Context, Result};
use aws_config::Region;
use aws_credential_types::Credentials;
use aws_sdk_s3::config::{BehaviorVersion, Builder as S3ConfigBuilder};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::Client;
use bytes::Bytes;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct S3Client {
    client: Client,
    bucket: String,
    endpoint: String,
    bunny_cdn_url: String,
}

impl S3Client {
    pub fn new(
        endpoint: &str,
        region: &str,
        access_key: &str,
        secret_key: &str,
        bucket: &str,
        cdn_url: &str,
    ) -> Result<Self> {
        let creds = Credentials::new(access_key, secret_key, None, None, "hetzner");
        let config = S3ConfigBuilder::new()
            // aws-config's feature 'behavior-version-latest' doesn't apply
            // here: the client is built directly from S3ConfigBuilder, and
            // without a behavior version the SDK panics on first use.
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .endpoint_url(endpoint)
            .credentials_provider(creds)
            .force_path_style(true) // Required for S3-compatible services
            .build();

        let client = Client::from_conf(config);
        Ok(Self {
            client,
            bucket: bucket.to_string(),
            endpoint: endpoint.to_string(),
            // Use the validated Config value, never a hardcoded fallback: a
            // fake pull zone makes uploads succeed while images render broken.
            bunny_cdn_url: cdn_url.trim_end_matches('/').to_string(),
        })
    }

    pub fn generate_key(&self, mime: &str) -> Option<String> {
        generate_key(mime)
    }

    // Upload file to S3
    pub async fn upload(&self, key: &str, data: Bytes, content_type: &str) -> Result<()> {
        let body = ByteStream::from(data.clone());

        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(body)
            .content_type(content_type)
            .send()
            .await
            .map_err(|e| {
                tracing::error!(
                    bucket = %self.bucket,
                    key = %key,
                    size = data.len(),
                    content_type = %content_type,
                    endpoint = %self.endpoint,
                    "S3 upload failed: {:?}",
                    e
                );
                anyhow::anyhow!("Failed to upload to S3: {}", e)
            })?;

        Ok(())
    }

    // Return the SDK stream without collecting the entire object.
    pub async fn get_object(
        &self,
        key: &str,
        range: Option<&str>,
    ) -> Result<aws_sdk_s3::operation::get_object::GetObjectOutput, axum::http::StatusCode> {
        use axum::http::StatusCode;
        self.client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .set_range(range.map(str::to_owned))
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(key = %key, error = %e, "S3 GET failed");
                match e.raw_response().map(|r| r.status().as_u16()) {
                    Some(404) => StatusCode::NOT_FOUND,
                    Some(416) => StatusCode::RANGE_NOT_SATISFIABLE,
                    _ => StatusCode::BAD_GATEWAY,
                }
            })
    }

    pub async fn ping(&self) -> Result<()> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await?;
        Ok(())
    }

    // Delete object from S3
    pub async fn delete(&self, key: &str) -> Result<()> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .context("Failed to delete object from S3")?;

        Ok(())
    }

    // Check if object exists
    pub async fn exists(&self, key: &str) -> Result<bool> {
        Ok(self.head_object(key).await?.is_some())
    }

    /// Object metadata without downloading the body (HEAD).
    pub async fn head_object(&self, key: &str) -> Result<Option<(u64, String)>> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(out) => {
                let size = out
                    .content_length()
                    .and_then(|n| u64::try_from(n).ok())
                    .context("Missing or invalid S3 Content-Length")?;
                let content_type = out
                    .content_type()
                    .unwrap_or("application/octet-stream")
                    .to_string();
                Ok(Some((size, content_type)))
            }
            Err(e) => {
                if e.raw_response().map(|r| r.status().as_u16()) == Some(404) {
                    Ok(None)
                } else {
                    Err(anyhow::anyhow!("S3 HEAD failed: {e}"))
                }
            }
        }
    }

    // Generate Bunny CDN URL for a given key
    pub fn get_cdn_url(&self, key: &str) -> String {
        let Ok(mut url) = reqwest::Url::parse(&self.bunny_cdn_url) else {
            return String::new();
        };
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty();
            for segment in key.split('/') {
                segments.push(segment);
            }
        } else {
            return String::new();
        }
        url.to_string()
    }

    // Note: CDN URL signing is not implemented yet (T6, backend side).
    // Private files are served through the authenticated backend proxy
    // (/internal/media/*key); this URL is only metadata for internal callers.
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MediaInfo {
    pub key: String,
    pub size: u64,
    pub content_type: String,
    pub cdn_url: String,
}

/// The original filename is metadata, never part of newly generated object keys.
pub fn generate_key(mime: &str) -> Option<String> {
    let extension = match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-m4v" => "m4v",
        "video/ogg" => "ogv",
        _ => return None,
    };
    Some(format!(
        "uploads/{}/{}.{}",
        jiff::Timestamp::now().as_second(),
        Uuid::new_v4(),
        extension
    ))
}

//! Redis is used only for request rate limiting; durable traffic quotas live in PostgreSQL.
use anyhow::Result;
use jiff::{civil::Date, tz::TimeZone, Timestamp};
use std::sync::Arc;
use tokio::sync::OnceCell;

pub(crate) fn today_utc() -> Date {
    Timestamp::now().to_zoned_datetime(TimeZone::UTC).date()
}

#[derive(Clone)]
pub struct RedisClient {
    client: redis::Client,
    connection: Arc<OnceCell<redis::aio::ConnectionManager>>,
}

impl RedisClient {
    pub fn new_lazy(redis_url: &str) -> Result<Self> {
        Ok(Self {
            client: redis::Client::open(redis_url)?,
            connection: Arc::new(OnceCell::new()),
        })
    }
    pub async fn new(redis_url: &str) -> Result<Self> {
        let client = Self::new_lazy(redis_url)?;
        client.ping().await?;
        Ok(client)
    }
    async fn get_connection(&self) -> Result<redis::aio::ConnectionManager> {
        Ok(self
            .connection
            .get_or_try_init(|| async {
                redis::aio::ConnectionManager::new(self.client.clone()).await
            })
            .await?
            .clone())
    }
    pub async fn ping(&self) -> Result<()> {
        let mut conn = self.get_connection().await?;
        let _: String = redis::cmd("PING").query_async(&mut conn).await?;
        Ok(())
    }
    pub async fn check_rate_limit(
        &self,
        key: &str,
        max_requests: u32,
        window_secs: u64,
    ) -> Result<bool> {
        let mut conn = self.get_connection().await?;
        // Atomic INCR + TTL, including repair of legacy keys without a TTL.
        let mut command = redis::cmd("EVAL");
        command
            .arg("local n=redis.call('INCR',KEYS[1]); if redis.call('TTL',KEYS[1]) < 0 then redis.call('EXPIRE',KEYS[1],ARGV[1]); end; return n")
            .arg(1).arg(key).arg(window_secs);
        // When Redis restarts, the manager only notices on the next command, which
        // fails. The second attempt waits for the new connection; at worst a
        // request counts twice.
        let current: u64 = match command.query_async(&mut conn).await {
            Ok(current) => current,
            Err(error) => {
                tracing::warn!(%error, "Redis command failed, retrying once");
                command.query_async(&mut conn).await?
            }
        };
        Ok(current <= u64::from(max_requests))
    }
    pub async fn check_ip_rate_limit(&self, ip: &str, max_per_hour: u32) -> Result<bool> {
        self.check_hourly_rate_limit(&format!("ip:{ip}"), max_per_hour)
            .await
    }
    pub async fn check_hourly_rate_limit(&self, identity: &str, max_per_hour: u32) -> Result<bool> {
        let hour = Timestamp::now().as_second().div_euclid(3600);
        self.check_rate_limit(
            &format!("media-gateway:ratelimit:{identity}:{hour}"),
            max_per_hour,
            3600,
        )
        .await
    }
}

//! Redis is used only for request rate limiting; durable traffic quotas live in PostgreSQL.
use anyhow::Result;
use jiff::{civil::Date, tz::TimeZone, Timestamp};
use redis::aio::ConnectionManager;
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

/// Callers give up after 3 s: this leaves room to notice a dead connection,
/// open another one and repeat the command.
const REDIS_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) fn today_utc() -> Date {
    Timestamp::now().to_zoned_datetime(TimeZone::UTC).date()
}

/// Errors the manager never recovers from by itself. It reconnects when the
/// connection is closed, but not when it goes silent (network cut, host down);
/// and if Redis rejects the login while reconnecting (wrong password for a
/// moment, too many clients), it keeps returning that same error forever.
fn is_stuck(error: &redis::RedisError) -> bool {
    error.is_timeout()
        || matches!(
            error.kind(),
            redis::ErrorKind::AuthenticationFailed | redis::ErrorKind::ResponseError
        )
}

#[derive(Clone)]
pub struct RedisClient {
    client: redis::Client,
    connection: Arc<Mutex<Connection>>,
}

#[derive(Default)]
struct Connection {
    manager: Option<ConnectionManager>,
    /// Which manager it is, so that only the one that failed is discarded.
    generation: u64,
}

impl RedisClient {
    pub fn new_lazy(redis_url: &str) -> Result<Self> {
        Ok(Self {
            client: redis::Client::open(redis_url)?,
            connection: Arc::default(),
        })
    }
    pub async fn new(redis_url: &str) -> Result<Self> {
        let client = Self::new_lazy(redis_url)?;
        client.ping().await?;
        Ok(client)
    }
    async fn get_connection(&self) -> Result<(ConnectionManager, u64)> {
        let mut connection = self.connection.lock().await;
        if let Some(manager) = &connection.manager {
            return Ok((manager.clone(), connection.generation));
        }
        let manager = ConnectionManager::new_with_backoff_and_timeouts(
            self.client.clone(),
            2,
            100,
            6,
            REDIS_TIMEOUT,
            REDIS_TIMEOUT,
        )
        .await?;
        connection.manager = Some(manager.clone());
        connection.generation += 1;
        Ok((manager, connection.generation))
    }
    /// Runs `command`, and once more if it fails. When Redis restarts, the
    /// manager only notices on the next command, which fails; the second attempt
    /// waits for the new connection.
    async fn run<T: redis::FromRedisValue>(&self, command: &redis::Cmd) -> Result<T> {
        let (mut manager, generation) = self.get_connection().await?;
        let error = match command.query_async(&mut manager).await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        tracing::warn!(%error, "Redis command failed, retrying once");
        if is_stuck(&error) {
            let mut connection = self.connection.lock().await;
            if connection.generation == generation {
                connection.manager = None;
            }
        }
        let (mut manager, _) = self.get_connection().await?;
        Ok(command.query_async(&mut manager).await?)
    }
    pub async fn ping(&self) -> Result<()> {
        let _: String = self.run(&redis::cmd("PING")).await?;
        Ok(())
    }
    pub async fn check_rate_limit(
        &self,
        key: &str,
        max_requests: u32,
        window_secs: u64,
    ) -> Result<bool> {
        // Atomic INCR + TTL, including repair of legacy keys without a TTL. At
        // worst, a retried request counts twice.
        let mut command = redis::cmd("EVAL");
        command
            .arg("local n=redis.call('INCR',KEYS[1]); if redis.call('TTL',KEYS[1]) < 0 then redis.call('EXPIRE',KEYS[1],ARGV[1]); end; return n")
            .arg(1).arg(key).arg(window_secs);
        let current: u64 = self.run(&command).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Falso Redis que responde `:1` a todo, salvo en las `dead` primeras
    /// conexiones: esas siguen abiertas, pero mudas.
    async fn fake_redis(dead: Arc<AtomicUsize>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for number in 0..usize::MAX {
                let (mut socket, _) = listener.accept().await.unwrap();
                let dead = dead.clone();
                tokio::spawn(async move {
                    let mut buffer = [0; 4096];
                    while let Ok(read @ 1..) = socket.read(&mut buffer).await {
                        if number < dead.load(Ordering::Relaxed) {
                            continue;
                        }
                        // Cada comando empieza por `*<argumentos>`.
                        let commands = buffer[..read].iter().filter(|b| **b == b'*').count();
                        let _ = socket.write_all(":1\r\n".repeat(commands).as_bytes()).await;
                    }
                });
            }
        });
        url
    }

    #[test]
    fn only_errors_the_manager_cannot_recover_from_discard_it() {
        use redis::{ErrorKind, RedisError};
        use std::io;
        let io_error = |kind: io::ErrorKind| RedisError::from(io::Error::from(kind));
        assert!(is_stuck(&io_error(io::ErrorKind::TimedOut)));
        assert!(is_stuck(&(ErrorKind::AuthenticationFailed, "auth").into()));
        assert!(is_stuck(&(ErrorKind::ResponseError, "select").into()));
        // De estos ya se ocupa el gestor.
        assert!(!is_stuck(&io_error(io::ErrorKind::BrokenPipe)));
        assert!(!is_stuck(&io_error(io::ErrorKind::ConnectionRefused)));
    }

    #[tokio::test]
    async fn a_connection_that_goes_silent_is_replaced() {
        let dead = Arc::new(AtomicUsize::new(0));
        let client = RedisClient::new_lazy(&fake_redis(dead.clone()).await).unwrap();
        assert!(client.check_rate_limit("k", 1, 60).await.unwrap());
        dead.store(1, Ordering::Relaxed);
        // El mismo margen que dan las rutas antes de responder 503.
        let limit = Duration::from_secs(3);
        let checks = (0..20).map(|_| client.check_rate_limit("k", 1, 60));
        let all = futures_util::future::try_join_all(checks);
        tokio::time::timeout(limit, all).await.unwrap().unwrap();
    }
}

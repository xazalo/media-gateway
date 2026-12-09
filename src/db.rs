use anyhow::Result;
use jiff::civil::Date;
use jiff_sqlx::Date as PgDate;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Database {
    pool: PgPool,
}

impl Database {
    pub async fn new(database_url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .connect(database_url)
            .await?;
        Ok(Self { pool })
    }

    /// Constructor sin conexión inicial, pensado para tests HTTP de middlewares
    /// que no tocan la base de datos. Producción usa [`Self::new`], que sí
    /// comprueba la conexión al arrancar.
    pub fn new_lazy(database_url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .connect_lazy(database_url)?;
        Ok(Self { pool })
    }

    pub async fn run_migrations(&self) -> Result<()> {
        // `raw_sql` runs the file over the *simple* protocol, which accepts the
        // multiple statements in the SQL files (`sqlx::query` would fail with
        // "cannot insert multiple commands into a prepared statement"). Both
        // files are idempotent (IF NOT EXISTS / ON CONFLICT), so re-running them
        // on every boot is safe.
        for migration_sql in [
            include_str!("../sql/001_traffic_tracking.sql"),
            include_str!("../sql/002_upload_binding.sql"),
        ] {
            sqlx::raw_sql(migration_sql).execute(&self.pool).await?;
        }
        Ok(())
    }

    /// Records which authenticated user uploaded an object key.
    ///
    /// The key is generated server-side with a UUID v4 (`S3Client::generate_key`),
    /// so a collision is not expected; still, refuse to rebind an existing key
    /// to a different user instead of silently trusting the second caller.
    pub async fn record_upload(&self, key: &str, user_id: Uuid) -> Result<()> {
        let result = sqlx::query(
            "INSERT INTO media_uploads (storage_key, user_id) VALUES ($1, $2) \
             ON CONFLICT (storage_key) DO NOTHING",
        )
        .bind(key)
        .bind(user_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 && self.upload_owner(key).await? != Some(user_id) {
            anyhow::bail!("storage_key already bound to another user");
        }
        Ok(())
    }

    /// Owner of an uploaded key, if the key was ever recorded.
    pub async fn upload_owner(&self, key: &str) -> Result<Option<Uuid>> {
        let row: Option<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM media_uploads WHERE storage_key = $1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(user_id,)| user_id))
    }

    // Daily traffic counters
    pub async fn increment_daily_traffic(
        &self,
        date: Date,
        metric_type: &str,
        amount: i64,
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO traffic_daily (date, metric_type, count, created_at, updated_at)
            VALUES ($1, $2, $3, NOW(), NOW())
            ON CONFLICT (date, metric_type)
            DO UPDATE SET count = traffic_daily.count + $3, updated_at = NOW()
            "#,
        )
        .bind(PgDate::from(date))
        .bind(metric_type)
        .bind(amount)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // Monthly traffic counters
    pub async fn increment_monthly_traffic(
        &self,
        month: Date,
        metric_type: &str,
        amount: i64,
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO traffic_monthly (month, metric_type, count, created_at, updated_at)
            VALUES ($1, $2, $3, NOW(), NOW())
            ON CONFLICT (month, metric_type)
            DO UPDATE SET count = traffic_monthly.count + $3, updated_at = NOW()
            "#,
        )
        .bind(PgDate::from(month))
        .bind(metric_type)
        .bind(amount)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // Per-user daily traffic counters
    pub async fn increment_user_daily_traffic(
        &self,
        date: Date,
        user_id: Uuid,
        metric_type: &str,
        amount: i64,
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO traffic_user_daily (date, user_id, metric_type, count, created_at, updated_at)
            VALUES ($1, $2, $3, $4, NOW(), NOW())
            ON CONFLICT (date, user_id, metric_type)
            DO UPDATE SET count = traffic_user_daily.count + $4, updated_at = NOW()
            "#,
        )
        .bind(PgDate::from(date))
        .bind(user_id)
        .bind(metric_type)
        .bind(amount)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // Get daily traffic stats
    pub async fn get_daily_stats(&self, date: Date) -> Result<DailyStats> {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT metric_type, count FROM traffic_daily WHERE date = $1")
                .bind(PgDate::from(date))
                .fetch_all(&self.pool)
                .await?;

        let mut stats = DailyStats::default();
        for (metric, count) in rows {
            match metric.as_str() {
                "bytes" => stats.bytes = count as u64,
                "downloads" => stats.downloads = count as u64,
                "requests" => stats.requests = count as u64,
                _ => {}
            }
        }
        Ok(stats)
    }

    // Get monthly traffic stats
    pub async fn get_monthly_stats(&self, month: Date) -> Result<MonthlyStats> {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT metric_type, count FROM traffic_monthly WHERE month = $1")
                .bind(PgDate::from(month))
                .fetch_all(&self.pool)
                .await?;

        let mut stats = MonthlyStats::default();
        for (metric, count) in rows {
            match metric.as_str() {
                "bytes" => stats.bytes = count as u64,
                "downloads" => stats.downloads = count as u64,
                "requests" => stats.requests = count as u64,
                _ => {}
            }
        }
        Ok(stats)
    }

    // Get user daily stats
    pub async fn get_user_daily_stats(&self, date: Date, user_id: Uuid) -> Result<UserDailyStats> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT metric_type, count FROM traffic_user_daily WHERE date = $1 AND user_id = $2",
        )
        .bind(PgDate::from(date))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        let mut stats = UserDailyStats::default();
        for (metric, count) in rows {
            match metric.as_str() {
                "bytes" => stats.bytes = count as u64,
                "downloads" => stats.downloads = count as u64,
                _ => {}
            }
        }
        Ok(stats)
    }

    /// Removes the key↔user binding when the object is deleted, so a stale
    /// key can never be bound again to a different user.
    pub async fn delete_upload(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM media_uploads WHERE storage_key = $1")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // Reset counters (for testing)
    pub async fn reset_all_counters(&self) -> Result<()> {
        sqlx::query("DELETE FROM traffic_daily")
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM traffic_monthly")
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM traffic_user_daily")
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct DailyStats {
    pub bytes: u64,
    pub downloads: u64,
    pub requests: u64,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct MonthlyStats {
    pub bytes: u64,
    pub downloads: u64,
    pub requests: u64,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct UserDailyStats {
    pub bytes: u64,
    pub downloads: u64,
}

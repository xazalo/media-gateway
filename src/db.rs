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
        // "cannot insert multiple commands into a prepared statement"). The
        // files are idempotent (IF NOT EXISTS / ON CONFLICT), so re-running them
        // on every boot is safe. IF NOT EXISTS alone is not safe when two
        // processes boot at once on a new database, hence the lock.
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(734927402)")
            .execute(&mut *tx)
            .await?;
        for migration_sql in [
            include_str!("../sql/001_traffic_tracking.sql"),
            include_str!("../sql/002_upload_binding.sql"),
            include_str!("../sql/003_upload_reconciliation.sql"),
        ] {
            sqlx::raw_sql(migration_sql).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Reserve a fresh key before PUT. A crashed process leaves a pending
    /// row eligible for reconciliation, but never a registerable object.
    pub async fn record_upload(&self, key: &str, user_id: Uuid) -> Result<()> {
        sqlx::query("INSERT INTO media_uploads (storage_key, user_id, reconcile_pending, upload_ready) VALUES ($1, $2, TRUE, FALSE)")
            .bind(key).bind(user_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn mark_upload_ready(&self, key: &str) -> Result<()> {
        let result = sqlx::query("UPDATE media_uploads SET upload_ready=TRUE WHERE storage_key=$1 AND reconcile_pending=TRUE AND upload_ready=FALSE")
            .bind(key).execute(&self.pool).await?;
        if result.rows_affected() != 1 {
            anyhow::bail!("upload reservation no longer exists");
        }
        Ok(())
    }

    /// Owner of an uploaded key, if the key was ever recorded.
    pub async fn upload_owner(&self, key: &str) -> Result<Option<Uuid>> {
        let row: Option<(Uuid,)> = sqlx::query_as(
            "SELECT user_id FROM media_uploads WHERE storage_key = $1 AND upload_ready=TRUE",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(user_id,)| user_id))
    }

    pub async fn pending_uploads(&self, after: &str) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT storage_key FROM media_uploads WHERE reconcile_pending AND created_at < NOW() - interval '24 hours' AND storage_key > $1 ORDER BY storage_key LIMIT 100")
            .bind(after).fetch_all(&self.pool).await?)
    }

    pub async fn reconciled(&self, key: &str) -> Result<()> {
        sqlx::query("UPDATE media_uploads SET reconcile_pending=FALSE WHERE storage_key=$1")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    // All reservation/reset writers take this transaction-scoped lock. It is
    // shared by all gateway replicas using this dedicated database.
    pub async fn reserve_traffic(
        &self,
        limits: &crate::config::TrafficLimits,
        user: Option<Uuid>,
        bytes: u64,
    ) -> Result<crate::traffic::LimitAction> {
        use crate::traffic::{decide_action, LimitAction};
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(734927401)")
            .execute(&mut *tx)
            .await?;
        let date = crate::redis::today_utc();
        let daily: Vec<(String, i64)> =
            sqlx::query_as("SELECT metric_type,count FROM traffic_daily WHERE date=$1")
                .bind(PgDate::from(date))
                .fetch_all(&mut *tx)
                .await?;
        let monthly: Vec<(String, i64)> =
            sqlx::query_as("SELECT metric_type,count FROM traffic_monthly WHERE month=$1")
                .bind(PgDate::from(date.first_of_month()))
                .fetch_all(&mut *tx)
                .await?;
        let get = |rows: &[(String, i64)], metric: &str| {
            rows.iter()
                .find(|(k, _)| k == metric)
                .map(|(_, n)| (*n).max(0) as u64)
                .unwrap_or(0)
        };
        let db = get(&daily, "bytes");
        let dd = get(&daily, "downloads");
        let mb = get(&monthly, "bytes");
        let action = decide_action([
            (db, limits.max_daily_bytes),
            (mb, limits.max_monthly_bytes),
            (dd, limits.max_daily_downloads),
        ]);
        if matches!(action, LimitAction::BlockAll | LimitAction::BlockNew) {
            return Ok(action);
        }
        if bytes > limits.max_daily_bytes.saturating_sub(db)
            || bytes > limits.max_monthly_bytes.saturating_sub(mb)
            || dd >= limits.max_daily_downloads
        {
            return Ok(LimitAction::BlockNew);
        }
        if let Some(uid) = user {
            let rows: Vec<(String, i64)> = sqlx::query_as(
                "SELECT metric_type,count FROM traffic_user_daily WHERE date=$1 AND user_id=$2",
            )
            .bind(PgDate::from(date))
            .bind(uid)
            .fetch_all(&mut *tx)
            .await?;
            if bytes
                > limits
                    .max_user_daily_bytes
                    .saturating_sub(get(&rows, "bytes"))
                || get(&rows, "bytes") >= limits.max_user_daily_bytes
                || get(&rows, "downloads") >= limits.max_user_daily_downloads
            {
                return Ok(LimitAction::BlockUser);
            }
            sqlx::query("INSERT INTO traffic_user_daily(date,user_id,metric_type,count) VALUES ($1,$2,'bytes',$3),($1,$2,'downloads',1) ON CONFLICT(date,user_id,metric_type) DO UPDATE SET count=traffic_user_daily.count+EXCLUDED.count,updated_at=NOW()")
                .bind(PgDate::from(date)).bind(uid).bind(i64::try_from(bytes)?).execute(&mut *tx).await?;
        }
        sqlx::query("INSERT INTO traffic_daily(date,metric_type,count) VALUES ($1,'bytes',$2),($1,'downloads',1),($1,'requests',1) ON CONFLICT(date,metric_type) DO UPDATE SET count=traffic_daily.count+EXCLUDED.count,updated_at=NOW()")
            .bind(PgDate::from(date)).bind(i64::try_from(bytes)?).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO traffic_monthly(month,metric_type,count) VALUES ($1,'bytes',$2),($1,'downloads',1),($1,'requests',1) ON CONFLICT(month,metric_type) DO UPDATE SET count=traffic_monthly.count+EXCLUDED.count,updated_at=NOW()")
            .bind(PgDate::from(date.first_of_month())).bind(i64::try_from(bytes)?).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(action)
    }

    pub async fn traffic_snapshot(&self, date: Date) -> Result<(DailyStats, MonthlyStats)> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(734927401)")
            .execute(&mut *tx)
            .await?;
        let daily: Vec<(String, i64)> =
            sqlx::query_as("SELECT metric_type,count FROM traffic_daily WHERE date=$1")
                .bind(PgDate::from(date))
                .fetch_all(&mut *tx)
                .await?;
        let monthly: Vec<(String, i64)> =
            sqlx::query_as("SELECT metric_type,count FROM traffic_monthly WHERE month=$1")
                .bind(PgDate::from(date.first_of_month()))
                .fetch_all(&mut *tx)
                .await?;
        let get = |rows: &[(String, i64)], metric: &str| {
            rows.iter()
                .find(|(k, _)| k == metric)
                .map(|(_, n)| (*n).max(0) as u64)
                .unwrap_or(0)
        };
        tx.commit().await?;
        Ok((
            DailyStats {
                bytes: get(&daily, "bytes"),
                downloads: get(&daily, "downloads"),
                requests: get(&daily, "requests"),
            },
            MonthlyStats {
                bytes: get(&monthly, "bytes"),
                downloads: get(&monthly, "downloads"),
                requests: get(&monthly, "requests"),
            },
        ))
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

    /// Quotas only read today's row, and visitor ids change every day, so old
    /// rows would pile up forever.
    pub async fn delete_user_traffic_before(&self, date: Date) -> Result<u64> {
        let result = sqlx::query("DELETE FROM traffic_user_daily WHERE date < $1")
            .bind(PgDate::from(date))
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    // Reset counters (for testing)
    pub async fn reset_all_counters(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(734927401)")
            .execute(&mut *tx)
            .await?;
        for table in [
            "DELETE FROM traffic_daily",
            "DELETE FROM traffic_monthly",
            "DELETE FROM traffic_user_daily",
        ] {
            sqlx::query(table).execute(&mut *tx).await?;
        }
        tx.commit().await?;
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

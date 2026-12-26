use crate::{config::TrafficLimits, db::Database, redis::today_utc};
use anyhow::Result;
use axum::http::StatusCode;
use jiff::{civil::Date, ToSpan};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitAction {
    Allow,
    Warning,
    Throttle,
    /// This user or visitor spent their own daily quota; others can go on.
    BlockUser,
    BlockNew,
    BlockAll,
}

impl LimitAction {
    /// Status that refuses the download, or `None` if it may proceed.
    pub fn refusal(self) -> Option<StatusCode> {
        match self {
            Self::Allow | Self::Warning | Self::Throttle => None,
            Self::BlockUser => Some(StatusCode::TOO_MANY_REQUESTS),
            Self::BlockNew | Self::BlockAll => Some(StatusCode::SERVICE_UNAVAILABLE),
        }
    }
}

/// Avoid floating point rounding and integer overflow at threshold boundaries.
pub fn decide_action(usage: [(u64, u64); 3]) -> LimitAction {
    let reached = |pct: u128| {
        usage
            .iter()
            .any(|&(used, limit)| u128::from(used) * 100 >= u128::from(limit) * pct)
    };
    if reached(100) {
        LimitAction::BlockAll
    } else if reached(95) {
        LimitAction::BlockNew
    } else if reached(90) {
        LimitAction::Throttle
    } else if reached(75) {
        LimitAction::Warning
    } else {
        LimitAction::Allow
    }
}

fn visitor_limits(limits: &TrafficLimits) -> TrafficLimits {
    TrafficLimits {
        max_user_daily_bytes: limits.max_user_daily_bytes / 5,
        max_user_daily_downloads: limits.max_user_daily_downloads / 5,
        ..limits.clone()
    }
}

#[derive(Clone)]
pub struct TrafficTracker {
    db: Database,
    limits: TrafficLimits,
}
impl TrafficTracker {
    pub fn new(db: Database, limits: TrafficLimits) -> Self {
        Self { db, limits }
    }
    /// Charge the requested response size before opening the S3 body. Reservations
    /// are conservative: interrupted/failed transfers are not refunded.
    pub async fn reserve(&self, user: Option<Uuid>, bytes: u64) -> Result<LimitAction> {
        self.db.reserve_traffic(&self.limits, user, bytes).await
    }
    /// Same, for someone without an account: a fifth of a user's daily quota, so
    /// that nobody can spend everyone's allowance without signing up.
    pub async fn reserve_visitor(&self, visitor: Uuid, bytes: u64) -> Result<LimitAction> {
        self.db
            .reserve_traffic(&visitor_limits(&self.limits), Some(visitor), bytes)
            .await
    }
    pub async fn get_stats(&self) -> Result<TrafficStats> {
        let today = today_utc();
        let (daily, monthly) = self.db.traffic_snapshot(today).await?;
        Ok(TrafficStats {
            daily,
            monthly,
            limits: TrafficLimitsInfo {
                max_daily_bytes: self.limits.max_daily_bytes,
                max_monthly_bytes: self.limits.max_monthly_bytes,
                max_daily_downloads: self.limits.max_daily_downloads,
            },
        })
    }
}
/// Days of per-user counters kept, in case a quota complaint has to be checked.
const USER_TRAFFIC_RETENTION_DAYS: i64 = 30;

fn retention_cutoff(today: Date) -> Date {
    today.saturating_sub(USER_TRAFFIC_RETENTION_DAYS.days())
}

/// Deletes old per-user counters at startup and then once a day.
pub fn spawn_cleanup(db: Database) {
    tokio::spawn(async move {
        loop {
            match db
                .delete_user_traffic_before(retention_cutoff(today_utc()))
                .await
            {
                Ok(rows) => tracing::info!(rows, "old user traffic counters deleted"),
                Err(error) => tracing::warn!(%error, "user traffic cleanup failed"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
        }
    });
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TrafficStats {
    pub daily: crate::db::DailyStats,
    pub monthly: crate::db::MonthlyStats,
    pub limits: TrafficLimitsInfo,
}
#[derive(Debug, Clone, serde::Serialize)]
pub struct TrafficLimitsInfo {
    pub max_daily_bytes: u64,
    pub max_monthly_bytes: u64,
    pub max_daily_downloads: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_personal_quota_is_the_clients_fault() {
        for (action, expected) in [
            (LimitAction::Allow, None),
            (LimitAction::Warning, None),
            (LimitAction::Throttle, None),
            (LimitAction::BlockUser, Some(StatusCode::TOO_MANY_REQUESTS)),
            (LimitAction::BlockNew, Some(StatusCode::SERVICE_UNAVAILABLE)),
            (LimitAction::BlockAll, Some(StatusCode::SERVICE_UNAVAILABLE)),
        ] {
            assert_eq!(action.refusal(), expected);
        }
    }
    #[test]
    fn cleanup_keeps_the_last_thirty_days() {
        use jiff::civil::date;
        assert_eq!(retention_cutoff(date(2027, 1, 15)), date(2026, 12, 16));
    }
    #[test]
    fn thresholds() {
        for (used, expected) in [
            (0, LimitAction::Allow),
            (74, LimitAction::Allow),
            (75, LimitAction::Warning),
            (89, LimitAction::Warning),
            (90, LimitAction::Throttle),
            (95, LimitAction::BlockNew),
            (100, LimitAction::BlockAll),
        ] {
            assert_eq!(decide_action([(used, 100), (0, 100), (0, 100)]), expected);
        }
    }
}

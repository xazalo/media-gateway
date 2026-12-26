use media_gateway::{
    config::TrafficLimits,
    db::Database,
    traffic::{LimitAction, TrafficTracker},
};

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL; resets all traffic counters"]
async fn concurrent_reservations_cannot_overspend_and_reset_is_consistent() {
    let url = std::env::var("TEST_DATABASE_URL").expect("isolated test database required");
    let db = Database::new(&url).await.unwrap();
    db.run_migrations().await.unwrap();
    db.reset_all_counters().await.unwrap();
    let limits = TrafficLimits {
        max_daily_bytes: 100,
        max_monthly_bytes: 100,
        max_daily_downloads: 100,
        max_user_daily_bytes: 100,
        max_user_daily_downloads: 100,
        max_requests_per_hour: 100,
    };
    let tracker = TrafficTracker::new(db.clone(), limits);
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let t = tracker.clone();
        tasks.spawn(async move { t.reserve(None, 30).await.unwrap() });
    }
    let mut accepted = 0;
    while let Some(action) = tasks.join_next().await {
        if !matches!(
            action.unwrap(),
            LimitAction::BlockNew | LimitAction::BlockAll
        ) {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 3);
    let stats = tracker.get_stats().await.unwrap();
    assert_eq!(stats.daily.bytes, 90);
    assert_eq!(stats.monthly.bytes, 90);
    db.reset_all_counters().await.unwrap();
    assert_eq!(tracker.get_stats().await.unwrap().daily.bytes, 0);
    assert_eq!(tracker.reserve(None, 30).await.unwrap(), LimitAction::Allow);
    db.reset_all_counters().await.unwrap();

    // A visitor stops at a fifth of a user's quota, and only that visitor.
    let (one, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let visit = |id, bytes| tracker.reserve_visitor(id, bytes);
    assert_eq!(visit(one, 20).await.unwrap(), LimitAction::Allow);
    assert_eq!(visit(one, 1).await.unwrap(), LimitAction::BlockUser);
    assert_eq!(visit(other, 20).await.unwrap(), LimitAction::Allow);
    assert_eq!(
        tracker.reserve(Some(one), 20).await.unwrap(),
        LimitAction::Allow
    );

    // Cleanup removes the rows before the date and only those.
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .date();
    let removed = |date| db.delete_user_traffic_before(date);
    assert_eq!(removed(today).await.unwrap(), 0);
    assert!(removed(today.tomorrow().unwrap()).await.unwrap() > 0);
    db.reset_all_counters().await.unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated test PostgreSQL; run with --ignored"]
async fn upload_binding_is_hidden_until_put_is_finalized() {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let db = media_gateway::db::Database::new(&url).await.unwrap();
    db.run_migrations().await.unwrap();
    let id = uuid::Uuid::new_v4();
    let key = format!("uploads/1/{id}.jpg");
    db.record_upload(&key, id).await.unwrap();
    assert_eq!(db.upload_owner(&key).await.unwrap(), None);
    assert!(db.record_upload(&key, id).await.is_err());
    db.mark_upload_ready(&key).await.unwrap();
    assert_eq!(db.upload_owner(&key).await.unwrap(), Some(id));
    db.delete_upload(&key).await.unwrap();
}

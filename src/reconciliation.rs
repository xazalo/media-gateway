//! Reconcile only new uploads older than 24h. Never delete on a missing or
//! unreachable backend; the backend must atomically retire the key first.
use crate::AppState;
use axum::http::StatusCode;
use std::time::Duration;

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut cursor = String::new();
        loop {
            match state.db.pending_uploads(&cursor).await {
                Ok(keys) if keys.is_empty() => cursor.clear(),
                Ok(keys) => {
                    for key in keys {
                        cursor = key.clone();
                        let result = crate::auth::backend_http()
                            .post(format!(
                                "{}/internal/media/retire-upload",
                                state.config.backend_internal_url
                            ))
                            .header("X-API-Key", &state.config.media_gateway_api_key)
                            .json(&serde_json::json!({"storage_key": key}))
                            .timeout(Duration::from_secs(10))
                            .send()
                            .await;
                        match result {
                            Ok(response)
                                if matches!(
                                    response.status(),
                                    StatusCode::NO_CONTENT | StatusCode::CONFLICT
                                ) =>
                            {
                                // 204: retired and queued; 409: registered in backend.
                                if let Err(error) = state.db.reconciled(&key).await {
                                    tracing::warn!(%error, "failed to mark upload reconciled");
                                }
                            }
                            Ok(response) => {
                                tracing::warn!(status=%response.status(), "upload reconciliation deferred")
                            }
                            Err(error) => {
                                tracing::warn!(%error, "backend unavailable for upload reconciliation")
                            }
                        }
                    }
                }
                Err(error) => {
                    cursor.clear();
                    tracing::warn!(%error, "upload reconciliation query failed");
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

pub mod ai;
pub mod config;
pub mod db;
pub mod domain;
pub mod handlers;
pub mod line;
pub mod memory;
pub mod scheduler;
pub mod tools;

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use sqlx::PgPool;
use tokio_util::task::TaskTracker;

/// Shared, read-only state for request handlers.
pub struct AppState {
    pub channel_secret: String,
    /// `None` = pairing mode (see `config::Config`).
    pub allowed_group_id: Option<String>,
    pub db: PgPool,
    pub line: line::client::LineClient,
    /// `None` when OPENAI_API_KEY is unset: natural-language input is off.
    pub ai: Option<ai::AiClient>,
    /// `None` when MEM0_API_KEY is unset: remembering/recall is off.
    pub memory: Option<memory::MemoryClient>,
    /// Business time zone (TZ_NAME) for "today" and displayed times.
    pub tz: jiff::tz::TimeZone,
    /// Background work spawned after a webhook was already answered 200.
    /// LINE won't redeliver those events, so shutdown drains this tracker
    /// instead of aborting the tasks.
    pub tasks: TaskTracker,
}

/// Builds the HTTP router. Kept in the library so integration tests in
/// `tests/` can drive it with `tower::ServiceExt::oneshot`.
pub fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/callback", post(handlers::callback))
        .with_state(state)
}

/// Railway health check: 200 only if the DB answers, so a deploy whose DB is
/// unreachable is never marked healthy.
async fn healthz(State(state): State<Arc<AppState>>) -> (StatusCode, &'static str) {
    match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => (StatusCode::OK, "ok"),
        Err(err) => {
            tracing::error!(error = %err, "healthz: database unreachable");
            (StatusCode::SERVICE_UNAVAILABLE, "db unavailable")
        }
    }
}

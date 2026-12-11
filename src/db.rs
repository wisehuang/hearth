//! Connection pool, migrations, and small cross-cutting queries.

use std::time::Duration;

use anyhow::{Context, Result};
use sqlx::PgPool;
use sqlx::migrate::Migrator;
use sqlx::postgres::PgPoolOptions;

/// Embedded at compile time from `migrations/`.
pub static MIGRATOR: Migrator = sqlx::migrate!();

/// Connects and brings the schema up to date. Runs on every start, so a
/// deploy never serves traffic against an old schema.
pub async fn connect(database_url: &str) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(5))
        .connect(database_url)
        .await
        .context("connect to DATABASE_URL")?;
    MIGRATOR.run(&pool).await.context("run migrations")?;
    Ok(pool)
}

/// Records a webhook event id; `false` means we have already seen it (a
/// redelivery) and the event must not be processed again.
pub async fn first_delivery(pool: &PgPool, webhook_event_id: &str) -> Result<bool> {
    let inserted = sqlx::query!(
        "INSERT INTO processed_events (webhook_event_id) VALUES ($1) ON CONFLICT DO NOTHING",
        webhook_event_id
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    async fn redelivered_event_is_detected(pool: PgPool) {
        assert!(first_delivery(&pool, "ev1").await.unwrap());
        assert!(!first_delivery(&pool, "ev1").await.unwrap());
        assert!(first_delivery(&pool, "ev2").await.unwrap());
    }

    #[sqlx::test]
    async fn seeds_are_present(pool: PgPool) {
        let slugs: Vec<String> =
            sqlx::query_scalar!("SELECT slug FROM persons ORDER BY rota_order")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(slugs, ["jonathan", "vicky"]);
        let chores: Vec<String> = sqlx::query_scalar!("SELECT key FROM chores ORDER BY key")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(chores, ["brush"], "dog walks are not tracked");
    }
}

//! One-off reminders: rows of kind 'reminder' in the scheduled_pushes queue
//! (delivered by the scheduler). Addressed by row id, like memos.

use anyhow::Result;
use jiff::Timestamp;
use jiff_sqlx::ToSqlx;
use serde_json::json;
use sqlx::PgPool;

#[derive(Debug, Clone, PartialEq)]
pub struct Reminder {
    pub id: i64,
    pub fire_at: Timestamp,
    pub text: String,
}

#[derive(Debug, PartialEq)]
pub enum CancelOutcome {
    Cancelled(Reminder),
    /// Already pushed (or given up on); nothing to cancel.
    NotPending,
    NotFound,
}

pub async fn schedule(pool: &PgPool, fire_at: Timestamp, text: &str) -> Result<Reminder> {
    let id = sqlx::query_scalar!(
        "INSERT INTO scheduled_pushes (kind, fire_at, payload) VALUES ('reminder', $1, $2) RETURNING id",
        fire_at.to_sqlx(),
        json!({ "text": text })
    )
    .fetch_one(pool)
    .await?;
    Ok(Reminder {
        id,
        fire_at,
        text: text.to_owned(),
    })
}

/// Reminders still waiting to be pushed, soonest first. Deferred ones are
/// excluded: the quota guard held them back for good (see [`deferred`]).
pub async fn upcoming(pool: &PgPool) -> Result<Vec<Reminder>> {
    let rows = sqlx::query!(
        r#"SELECT id, fire_at, payload->>'text' AS "text!"
           FROM scheduled_pushes
           WHERE kind = 'reminder' AND sent_at IS NULL AND failed_at IS NULL AND deferred_at IS NULL
           ORDER BY fire_at, id"#
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Reminder {
            id: r.id,
            fire_at: r.fire_at.to_jiff(),
            text: r.text,
        })
        .collect())
}

/// Reminders the quota guard held back that were due on or after `since`.
/// Nothing re-sends a deferred row, so the 「今天」 reply is where they
/// surface; the window keeps old ones from piling up there forever.
pub async fn deferred(pool: &PgPool, since: Timestamp) -> Result<Vec<Reminder>> {
    let rows = sqlx::query!(
        r#"SELECT id, fire_at, payload->>'text' AS "text!"
           FROM scheduled_pushes
           WHERE kind = 'reminder' AND deferred_at IS NOT NULL AND sent_at IS NULL
             AND fire_at >= $1
           ORDER BY fire_at, id"#,
        since.to_sqlx()
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Reminder {
            id: r.id,
            fire_at: r.fire_at.to_jiff(),
            text: r.text,
        })
        .collect())
}

/// Deletes a pending reminder. A row currently claimed by the scheduler may
/// still go out; the lease window makes that race short and harmless.
pub async fn cancel(pool: &PgPool, id: i64) -> Result<CancelOutcome> {
    let deleted = sqlx::query!(
        r#"DELETE FROM scheduled_pushes
           WHERE id = $1 AND kind = 'reminder' AND sent_at IS NULL AND failed_at IS NULL
           RETURNING id, fire_at, payload->>'text' AS "text!""#,
        id
    )
    .fetch_optional(pool)
    .await?;
    if let Some(r) = deleted {
        return Ok(CancelOutcome::Cancelled(Reminder {
            id: r.id,
            fire_at: r.fire_at.to_jiff(),
            text: r.text,
        }));
    }
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM scheduled_pushes WHERE id = $1 AND kind = 'reminder') AS "e!""#,
        id
    )
    .fetch_one(pool)
    .await?;
    Ok(if exists {
        CancelOutcome::NotPending
    } else {
        CancelOutcome::NotFound
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    async fn schedule_list_cancel(pool: PgPool) {
        let at: Timestamp = "2026-12-20T01:00:00Z".parse().unwrap();
        let r = schedule(&pool, at, "繳電費").await.unwrap();

        let texts: Vec<String> = upcoming(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.text)
            .collect();
        assert_eq!(
            texts,
            ["記得帶維妮去看醫生", "繳電費"],
            "seeded vet reminder first"
        );

        assert_eq!(
            cancel(&pool, r.id).await.unwrap(),
            CancelOutcome::Cancelled(r.clone())
        );
        assert_eq!(cancel(&pool, r.id).await.unwrap(), CancelOutcome::NotFound);

        sqlx::query!("UPDATE scheduled_pushes SET sent_at = now() WHERE kind = 'reminder'")
            .execute(&pool)
            .await
            .unwrap();
        let vet = sqlx::query_scalar!("SELECT id FROM scheduled_pushes")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(cancel(&pool, vet).await.unwrap(), CancelOutcome::NotPending);
        assert!(upcoming(&pool).await.unwrap().is_empty());
    }

    #[sqlx::test]
    async fn deferred_reminders_leave_upcoming_and_age_out(pool: PgPool) {
        sqlx::query!("UPDATE scheduled_pushes SET deferred_at = fire_at")
            .execute(&pool)
            .await
            .unwrap();
        assert!(upcoming(&pool).await.unwrap().is_empty());
        // The vet reminder fires 2026-12-18T10:00Z.
        let since = |s: &str| s.parse::<Timestamp>().unwrap();
        assert_eq!(
            deferred(&pool, since("2026-12-18T00:00:00Z"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            deferred(&pool, since("2026-12-19T00:00:00Z"))
                .await
                .unwrap()
                .is_empty()
        );
    }
}

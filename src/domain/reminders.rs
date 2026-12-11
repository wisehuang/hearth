//! Reminders. A one-off reminder is a row of kind 'reminder' in the
//! scheduled_pushes queue (delivered by the scheduler). A daily reminder is
//! a rule in daily_reminders that [`enqueue_daily`] turns into a row of kind
//! 'daily_reminder' each day (its own kind so the quota can tell them apart). Both are addressed by one id space (shared sequence), like memos.

use anyhow::Result;
use jiff::Timestamp;
use jiff::civil::Time;
use jiff::tz::TimeZone;
use jiff_sqlx::ToSqlx;
use serde_json::json;
use sqlx::PgPool;

use crate::domain::chores::local_date;

#[derive(Debug, Clone, PartialEq)]
pub struct Reminder {
    pub id: i64,
    /// For a daily reminder, its next occurrence.
    pub fire_at: Timestamp,
    pub text: String,
    pub daily: bool,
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
        daily: false,
    })
}

/// A reminder pushed every day at local time `at`, starting with its next
/// occurrence after `now`.
pub async fn schedule_daily(
    pool: &PgPool,
    at: Time,
    text: &str,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<Reminder> {
    let fire_at = next_daily(at, now, tz)?;
    let id = sqlx::query_scalar!(
        "INSERT INTO daily_reminders (local_time, text, next_fire_at) VALUES ($1, $2, $3) RETURNING id",
        at.to_sqlx(),
        text,
        fire_at.to_sqlx()
    )
    .fetch_one(pool)
    .await?;
    Ok(Reminder {
        id,
        fire_at,
        text: text.to_owned(),
        daily: true,
    })
}

/// The first time strictly after `now` that the local clock shows `at`.
fn next_daily(at: Time, now: Timestamp, tz: &TimeZone) -> Result<Timestamp> {
    let mut date = local_date(now, tz);
    loop {
        let t = date
            .to_datetime(at)
            .to_zoned_datetime(tz.clone())?
            .timestamp();
        if t > now {
            return Ok(t);
        }
        date = date.tomorrow()?;
    }
}

/// Queues today's push for every daily reminder that is due, and moves the
/// rule to its next occurrence. Delivery, the 23h expiry and the 200-message
/// limit treat the row like a one-off; it is exempt from the monthly
/// reminder cap (decision 2026-12-11, see `quota::REMINDER_KINDS`).
pub async fn enqueue_daily(pool: &PgPool, now: Timestamp, tz: &TimeZone) -> Result<()> {
    let due = sqlx::query!(
        "SELECT id, local_time, text, next_fire_at FROM daily_reminders WHERE next_fire_at <= $1",
        now.to_sqlx()
    )
    .fetch_all(pool)
    .await?;
    for rule in due {
        let at = rule.local_time.to_jiff();
        let next = next_daily(at, now, tz)?;
        // Queue the latest occurrence at or before `now`, not the stored one:
        // after downtime the missed days are skipped (no catch-up burst) and
        // today's still goes out if its time has passed.
        let latest = next
            .to_zoned_datetime(tz.clone())
            .date()
            .yesterday()?
            .to_datetime(at)
            .to_zoned_datetime(tz.clone())?
            .timestamp();
        let mut tx = pool.begin().await?;
        // Compare-and-set on next_fire_at: of two overlapping ticks (or
        // deploys), only one advances the rule, so only one row is queued.
        let claimed = sqlx::query!(
            "UPDATE daily_reminders SET next_fire_at = $3 WHERE id = $1 AND next_fire_at = $2",
            rule.id,
            rule.next_fire_at,
            next.to_sqlx()
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if claimed == 1 {
            sqlx::query!(
                "INSERT INTO scheduled_pushes (kind, fire_at, payload) VALUES ('daily_reminder', $1, $2)",
                latest.to_sqlx(),
                json!({ "text": rule.text })
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// Reminders still waiting to be pushed, soonest first: one-offs and daily
/// rules (at their next occurrence). Deferred one-offs are excluded: the
/// quota guard held them back for good (see [`deferred`]).
pub async fn upcoming(pool: &PgPool) -> Result<Vec<Reminder>> {
    let rows = sqlx::query!(
        r#"SELECT id AS "id!", fire_at AS "fire_at!", text AS "text!", daily AS "daily!"
           FROM (
               SELECT id, fire_at, payload->>'text' AS text, false AS daily
               FROM scheduled_pushes
               WHERE kind = 'reminder' AND sent_at IS NULL AND failed_at IS NULL AND deferred_at IS NULL
               UNION ALL
               SELECT id, next_fire_at, text, true FROM daily_reminders
           ) r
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
            daily: r.daily,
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
           WHERE kind IN ('reminder', 'daily_reminder') AND deferred_at IS NOT NULL AND sent_at IS NULL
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
            daily: false,
        })
        .collect())
}

/// Deletes a pending reminder, or stops a daily one (an occurrence already
/// queued keeps its own id). A row currently claimed by the scheduler may
/// still go out; the lease window makes that race short and harmless.
pub async fn cancel(pool: &PgPool, id: i64) -> Result<CancelOutcome> {
    let rule = sqlx::query!(
        "DELETE FROM daily_reminders WHERE id = $1 RETURNING id, next_fire_at, text",
        id
    )
    .fetch_optional(pool)
    .await?;
    if let Some(r) = rule {
        return Ok(CancelOutcome::Cancelled(Reminder {
            id: r.id,
            fire_at: r.next_fire_at.to_jiff(),
            text: r.text,
            daily: true,
        }));
    }
    let deleted = sqlx::query!(
        r#"DELETE FROM scheduled_pushes
           WHERE id = $1 AND kind IN ('reminder', 'daily_reminder') AND sent_at IS NULL AND failed_at IS NULL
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
            daily: false,
        }));
    }
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM scheduled_pushes WHERE id = $1 AND kind IN ('reminder', 'daily_reminder')) AS "e!""#,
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
    async fn daily_reminders_share_ids_with_one_offs(pool: PgPool) {
        let tz = TimeZone::get("Asia/Taipei").unwrap();
        // 12/12 20:00 Taipei; 08:00 has passed, so the first one is tomorrow.
        let now: Timestamp = "2026-12-12T12:00:00Z".parse().unwrap();
        let d = schedule_daily(&pool, jiff::civil::time(8, 0, 0, 0), "吃藥", now, &tz)
            .await
            .unwrap();
        assert_eq!(d.fire_at, "2026-12-13T00:00:00Z".parse().unwrap());
        let one_off = schedule(&pool, now + jiff::SignedDuration::from_hours(1), "倒垃圾")
            .await
            .unwrap();
        assert_ne!(d.id, one_off.id, "one sequence for both kinds");

        let listed: Vec<(String, bool)> = upcoming(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.text, r.daily))
            .collect();
        assert_eq!(
            listed,
            [
                ("倒垃圾".to_owned(), false),
                ("吃藥".to_owned(), true),
                ("記得帶維妮去看醫生".to_owned(), false)
            ]
        );

        assert_eq!(
            cancel(&pool, d.id).await.unwrap(),
            CancelOutcome::Cancelled(d.clone())
        );
        assert_eq!(cancel(&pool, d.id).await.unwrap(), CancelOutcome::NotFound);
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

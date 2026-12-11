//! Reminders. A one-off reminder is a row of kind 'reminder' in the
//! scheduled_pushes queue (delivered by the scheduler). A daily reminder is
//! a rule in daily_reminders that [`enqueue_daily`] turns into a row of kind
//! 'daily_reminder' each day (its own kind so the quota can tell them apart).
//! Both are addressed by one id space (shared sequence), like memos.
//!
//! A reminder can @ persons: everyone listed, or (daily only) one of them
//! per calendar day in turn, anchored like the brush rota. Queued rows carry
//! the person ids as `payload.persons` (`scheduler::Payload`), which the
//! scheduler resolves to LINE accounts when it sends.

use std::collections::HashMap;

use anyhow::Result;
use jiff::Timestamp;
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff_sqlx::ToSqlx;
use serde_json::json;
use sqlx::PgPool;

use crate::domain::chores::{local_date, rota_assignee};

#[derive(Debug, Clone, PartialEq)]
pub struct Reminder {
    pub id: i64,
    /// For a daily reminder, its next occurrence (or the one asked for).
    pub fire_at: Timestamp,
    pub text: String,
    pub daily: bool,
    /// Display names of who the occurrence at `fire_at` mentions.
    pub people: Vec<String>,
    /// The persons take turns, one per day (daily reminders only).
    pub rotate: bool,
}

#[derive(Debug, PartialEq)]
pub enum CancelOutcome {
    Cancelled(Reminder),
    /// Already pushed (or given up on); nothing to cancel.
    NotPending,
    NotFound,
}

/// A one-off reminder mentioning `persons` (ids; may be empty).
pub async fn schedule(
    pool: &PgPool,
    fire_at: Timestamp,
    text: &str,
    persons: &[i64],
) -> Result<Reminder> {
    let id = sqlx::query_scalar!(
        "INSERT INTO scheduled_pushes (kind, fire_at, payload) VALUES ('reminder', $1, $2) RETURNING id",
        fire_at.to_sqlx(),
        json!({ "text": text, "persons": persons })
    )
    .fetch_one(pool)
    .await?;
    Ok(Reminder {
        id,
        fire_at,
        text: text.to_owned(),
        daily: false,
        people: named(&names(pool).await?, persons),
        rotate: false,
    })
}

/// A reminder pushed every day at local time `at`, starting with its next
/// occurrence after `now`. With `rotate`, `persons[0]` is on duty today
/// (the local date of `now`, even if today's time has passed) and the next
/// in `persons` each following day; otherwise all of `persons` are
/// mentioned. Rotating needs at least two persons.
pub async fn schedule_daily(
    pool: &PgPool,
    at: Time,
    text: &str,
    persons: &[i64],
    rotate: bool,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<Reminder> {
    anyhow::ensure!(!rotate || persons.len() >= 2, "rotation needs two persons");
    let fire_at = next_daily(at, now, tz)?;
    let rota_start = rotate.then(|| local_date(now, tz));
    let id = sqlx::query_scalar!(
        "INSERT INTO daily_reminders (local_time, text, next_fire_at, person_ids, rota_start_date)
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
        at.to_sqlx(),
        text,
        fire_at.to_sqlx(),
        persons,
        rota_start.map(|d| d.to_sqlx())
    )
    .fetch_one(pool)
    .await?;
    let on = on_duty(persons, rota_start, local_date(fire_at, tz));
    Ok(Reminder {
        id,
        fire_at,
        text: text.to_owned(),
        daily: true,
        people: named(&names(pool).await?, &on),
        rotate,
    })
}

/// Who a daily reminder mentions on `date`: everyone, or with a rota start
/// the one whose turn it is.
fn on_duty(persons: &[i64], rota_start: Option<Date>, date: Date) -> Vec<i64> {
    match (rota_start, persons.first()) {
        (Some(start), Some(&first)) => rota_assignee(persons, start, first, date)
            .into_iter()
            .collect(),
        _ => persons.to_vec(),
    }
}

/// Display name by person id.
async fn names(pool: &PgPool) -> Result<HashMap<i64, String>> {
    Ok(sqlx::query!("SELECT id, display_name FROM persons")
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.id, r.display_name))
        .collect())
}

fn named(names: &HashMap<i64, String>, ids: &[i64]) -> Vec<String> {
    ids.iter().filter_map(|id| names.get(id).cloned()).collect()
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
        "SELECT id, local_time, text, next_fire_at, person_ids, rota_start_date
         FROM daily_reminders WHERE next_fire_at <= $1",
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
        let latest_date = next.to_zoned_datetime(tz.clone()).date().yesterday()?;
        let latest = latest_date
            .to_datetime(at)
            .to_zoned_datetime(tz.clone())?
            .timestamp();
        // The occurrence's own date picks the person, not `now`'s (a 23:59
        // reminder queued just after midnight is still that day's).
        let persons = on_duty(
            &rule.person_ids,
            rule.rota_start_date.map(|d| d.to_jiff()),
            latest_date,
        );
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
                json!({ "text": rule.text, "persons": persons })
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
pub async fn upcoming(pool: &PgPool, tz: &TimeZone) -> Result<Vec<Reminder>> {
    let names = names(pool).await?;
    let one_offs = sqlx::query!(
        r#"SELECT id, fire_at, payload->>'text' AS "text!",
                  ARRAY(SELECT jsonb_array_elements_text(COALESCE(payload->'persons', '[]'))::bigint) AS "persons!"
           FROM scheduled_pushes
           WHERE kind = 'reminder' AND sent_at IS NULL AND failed_at IS NULL AND deferred_at IS NULL"#
    )
    .fetch_all(pool)
    .await?;
    let mut out: Vec<Reminder> = one_offs
        .into_iter()
        .map(|r| Reminder {
            id: r.id,
            fire_at: r.fire_at.to_jiff(),
            text: r.text,
            daily: false,
            people: named(&names, &r.persons),
            rotate: false,
        })
        .collect();
    let rules = sqlx::query!(
        "SELECT id, next_fire_at, text, person_ids, rota_start_date FROM daily_reminders"
    )
    .fetch_all(pool)
    .await?;
    out.extend(rules.into_iter().map(|r| {
        let fire_at = r.next_fire_at.to_jiff();
        let rota_start = r.rota_start_date.map(|d| d.to_jiff());
        Reminder {
            id: r.id,
            fire_at,
            text: r.text,
            daily: true,
            people: named(
                &names,
                &on_duty(&r.person_ids, rota_start, local_date(fire_at, tz)),
            ),
            rotate: rota_start.is_some(),
        }
    }));
    out.sort_by_key(|r| (r.fire_at, r.id));
    Ok(out)
}

/// Every daily reminder as it occurs on `date` (whether or not it has fired
/// yet), with who it mentions that day; by time of day.
pub async fn daily_on(pool: &PgPool, date: Date, tz: &TimeZone) -> Result<Vec<Reminder>> {
    let names = names(pool).await?;
    let rules = sqlx::query!(
        "SELECT id, local_time, text, person_ids, rota_start_date FROM daily_reminders"
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rules.len());
    for r in rules {
        let rota_start = r.rota_start_date.map(|d| d.to_jiff());
        out.push(Reminder {
            id: r.id,
            fire_at: date
                .to_datetime(r.local_time.to_jiff())
                .to_zoned_datetime(tz.clone())?
                .timestamp(),
            text: r.text,
            daily: true,
            people: named(&names, &on_duty(&r.person_ids, rota_start, date)),
            rotate: rota_start.is_some(),
        });
    }
    out.sort_by_key(|r| (r.fire_at, r.id));
    Ok(out)
}

/// Reminders the quota guard held back that were due on or after `since`.
/// Nothing re-sends a deferred row, so the 「今天」 reply is where they
/// surface; the window keeps old ones from piling up there forever.
/// They carry no `people` (the 「今天」 list doesn't show them).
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
            people: Vec::new(),
            rotate: false,
        })
        .collect())
}

/// Deletes a pending reminder, or stops a daily one (an occurrence already
/// queued keeps its own id). A row currently claimed by the scheduler may
/// still go out; the lease window makes that race short and harmless.
/// The returned reminder carries no `people` (the reply doesn't show them).
pub async fn cancel(pool: &PgPool, id: i64) -> Result<CancelOutcome> {
    let rule = sqlx::query!(
        "DELETE FROM daily_reminders WHERE id = $1
         RETURNING id, next_fire_at, text, rota_start_date IS NOT NULL AS \"rotate!\"",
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
            people: Vec::new(),
            rotate: r.rotate,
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
            people: Vec::new(),
            rotate: false,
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

    fn taipei() -> TimeZone {
        TimeZone::get("Asia/Taipei").unwrap()
    }

    async fn ids(pool: &PgPool) -> (i64, i64) {
        let r = sqlx::query!("SELECT id, slug FROM persons")
            .fetch_all(pool)
            .await
            .unwrap();
        let id = |slug: &str| r.iter().find(|p| p.slug == slug).unwrap().id;
        (id("jonathan"), id("vicky"))
    }

    #[sqlx::test]
    async fn rotation_is_anchored_to_the_day_it_was_set(pool: PgPool) {
        let tz = taipei();
        let (j, v) = ids(&pool).await;
        // Set 12/12 22:00 Taipei, "today Jonathan", for 21:00 daily: today's
        // has passed, so the first push (12/13) is already Vicky's.
        let now: Timestamp = "2026-12-12T14:00:00Z".parse().unwrap();
        let at = jiff::civil::time(21, 0, 0, 0);
        let r = schedule_daily(&pool, at, "刷牙", &[j, v], true, now, &tz)
            .await
            .unwrap();
        assert_eq!(r.fire_at, "2026-12-13T13:00:00Z".parse().unwrap());
        assert_eq!(
            (r.people.clone(), r.rotate),
            (vec!["Vicky".to_owned()], true)
        );
        assert_eq!(upcoming(&pool, &tz).await.unwrap()[0].people, ["Vicky"]);

        let on = |d| daily_on(&pool, d, &tz);
        assert_eq!(
            on(jiff::civil::date(2026, 12, 12)).await.unwrap()[0].people,
            ["Jonathan"]
        );
        assert_eq!(
            on(jiff::civil::date(2027, 1, 2)).await.unwrap()[0].people,
            ["Vicky"],
            "21 days on, across the year end"
        );

        // Fixed (non-rotating) mentions everyone, in the given order.
        let both = schedule_daily(&pool, at, "倒垃圾", &[v, j], false, now, &tz)
            .await
            .unwrap();
        assert_eq!(both.people, ["Vicky", "Jonathan"]);
        assert!(
            schedule_daily(&pool, at, "x", &[j], true, now, &tz)
                .await
                .is_err(),
            "rotation needs two"
        );
    }

    #[sqlx::test]
    async fn queued_occurrence_names_that_days_person(pool: PgPool) {
        let tz = taipei();
        let (j, v) = ids(&pool).await;
        // 12/12 10:00 Taipei, Jonathan today, at 23:59.
        let set: Timestamp = "2026-12-12T02:00:00Z".parse().unwrap();
        schedule_daily(
            &pool,
            jiff::civil::time(23, 59, 0, 0),
            "關瓦斯",
            &[j, v],
            true,
            set,
            &tz,
        )
        .await
        .unwrap();
        // Queued only after midnight (12/13 00:00:30): still 12/12's, Jonathan's.
        enqueue_daily(&pool, "2026-12-12T16:00:30Z".parse().unwrap(), &tz)
            .await
            .unwrap();
        let payload = sqlx::query_scalar!(
            "SELECT payload FROM scheduled_pushes WHERE kind = 'daily_reminder'"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(payload, json!({"text": "關瓦斯", "persons": [j]}));
    }

    #[sqlx::test]
    async fn schedule_list_cancel(pool: PgPool) {
        let at: Timestamp = "2026-12-20T01:00:00Z".parse().unwrap();
        let r = schedule(&pool, at, "繳電費", &[]).await.unwrap();

        let texts: Vec<String> = upcoming(&pool, &taipei())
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
        assert!(upcoming(&pool, &taipei()).await.unwrap().is_empty());
    }

    #[sqlx::test]
    async fn daily_reminders_share_ids_with_one_offs(pool: PgPool) {
        let tz = taipei();
        // 12/12 20:00 Taipei; 08:00 has passed, so the first one is tomorrow.
        let now: Timestamp = "2026-12-12T12:00:00Z".parse().unwrap();
        let d = schedule_daily(
            &pool,
            jiff::civil::time(8, 0, 0, 0),
            "吃藥",
            &[],
            false,
            now,
            &tz,
        )
        .await
        .unwrap();
        assert_eq!(d.fire_at, "2026-12-13T00:00:00Z".parse().unwrap());
        let one_off = schedule(
            &pool,
            now + jiff::SignedDuration::from_hours(1),
            "倒垃圾",
            &[],
        )
        .await
        .unwrap();
        assert_ne!(d.id, one_off.id, "one sequence for both kinds");

        let listed: Vec<(String, bool)> = upcoming(&pool, &taipei())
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
        assert!(upcoming(&pool, &taipei()).await.unwrap().is_empty());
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

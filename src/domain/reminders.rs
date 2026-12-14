//! Reminders. A one-off reminder is a row of kind 'reminder' in the
//! scheduled_pushes queue (delivered by the scheduler). A recurring one
//! (daily, weekly, monthly) is a rule in daily_reminders that
//! [`enqueue_recurring`] turns into a row of kind 'daily_reminder' at each
//! occurrence (its own kind so the quota can tell them apart).
//! Both are addressed by one id space (shared sequence), like memos.
//!
//! A reminder can @ persons: everyone listed, or (recurring only) one of
//! them per occurrence in turn. Queued rows carry the person ids as
//! `payload.persons` (`scheduler::Payload`), which the scheduler resolves to
//! LINE accounts when it sends.

use std::collections::HashMap;

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::tz::TimeZone;
use jiff_sqlx::ToSqlx;
use serde_json::json;
use sqlx::PgPool;

use crate::domain::chores::local_date;

#[derive(Debug, Clone, PartialEq)]
pub enum Repeat {
    Once,
    Daily,
    /// On these weekdays (at least one).
    Weekly(Vec<Weekday>),
    /// On this day of the month (1-31); the last day of a shorter month.
    Monthly(i8),
}

impl Repeat {
    /// Whether a recurring reminder occurs on `date`.
    fn falls_on(&self, date: Date) -> bool {
        match self {
            Repeat::Once => false,
            Repeat::Daily => true,
            Repeat::Weekly(days) => days.contains(&date.weekday()),
            Repeat::Monthly(day) => date.day() == (*day).min(date.days_in_month()),
        }
    }

    /// From the rule's columns (the table's CHECKs keep them valid).
    fn from_columns(weekdays: Option<Vec<i16>>, month_day: Option<i16>) -> Result<Self> {
        Ok(match (weekdays, month_day) {
            (Some(days), _) => Repeat::Weekly(
                days.into_iter()
                    .map(|d| Ok(Weekday::from_monday_one_offset(d.try_into()?)?))
                    .collect::<Result<_>>()?,
            ),
            (None, Some(day)) => Repeat::Monthly(day.try_into()?),
            (None, None) => Repeat::Daily,
        })
    }

    fn to_columns(&self) -> (Option<Vec<i16>>, Option<i16>) {
        match self {
            Repeat::Once | Repeat::Daily => (None, None),
            Repeat::Weekly(days) => (
                Some(
                    days.iter()
                        .map(|d| d.to_monday_one_offset().into())
                        .collect(),
                ),
                None,
            ),
            Repeat::Monthly(day) => (None, Some((*day).into())),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reminder {
    pub id: i64,
    /// For a recurring reminder, its next occurrence (or the one asked for).
    pub fire_at: Timestamp,
    pub text: String,
    pub repeat: Repeat,
    /// Display names of who the occurrence at `fire_at` mentions.
    pub people: Vec<String>,
    /// The persons take turns, one per occurrence (recurring only).
    pub rotate: bool,
}

/// What a reminder should be, for [`create`] and [`replace`].
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Local time. A recurring reminder repeats at its time of day, first on
    /// or after its date.
    pub at: DateTime,
    pub text: String,
    /// Who to mention (ids; may be empty).
    pub persons: Vec<i64>,
    pub repeat: Repeat,
    /// Take turns instead of mentioning everyone. Daily: `persons[0]` is on
    /// duty on `at`'s date (today, even if today's time has passed) and the
    /// next person each following day. Weekly and monthly: `persons[0]` has
    /// the first occurrence. Needs a recurring reminder and at least two persons.
    pub rotate: bool,
}

/// An existing reminder, for editing.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    pub plan: Plan,
    /// When it goes out next; [`replace`] checks that this still holds.
    pub fire_at: Timestamp,
    /// The date of `persons[0]`'s turn, if they take turns.
    pub rota_start: Option<Date>,
}

#[derive(Debug, PartialEq)]
pub enum CancelOutcome {
    Cancelled(Reminder),
    /// Already pushed (or given up on); nothing to cancel.
    NotPending,
    NotFound,
}

/// Saves a new reminder; `None` if it is a one-off whose time has passed.
pub async fn create(
    pool: &PgPool,
    plan: &Plan,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<Option<Reminder>> {
    let Some(fire_at) = first_fire(plan, now, tz)? else {
        return Ok(None);
    };
    let rota_start = new_rota_start(plan, fire_at, now, tz)?;
    let mut tx = pool.begin().await?;
    let id = insert(&mut tx, None, plan, fire_at, rota_start).await?;
    tx.commit().await?;
    saved(pool, id, plan, fire_at, rota_start, tz)
        .await
        .map(Some)
}

/// The pending reminder `id` as it is now.
pub async fn find(pool: &PgPool, id: i64, tz: &TimeZone) -> Result<Option<Stored>> {
    let rule = sqlx::query!(
        "SELECT next_fire_at, local_time, text, person_ids, rota_start_date, weekdays, month_day
         FROM daily_reminders WHERE id = $1",
        id
    )
    .fetch_optional(pool)
    .await?;
    if let Some(r) = rule {
        let rota_start = r.rota_start_date.map(|d| d.to_jiff());
        return Ok(Some(Stored {
            plan: Plan {
                at: local_date(r.next_fire_at.to_jiff(), tz).to_datetime(r.local_time.to_jiff()),
                text: r.text,
                persons: r.person_ids,
                repeat: Repeat::from_columns(r.weekdays, r.month_day)?,
                rotate: rota_start.is_some(),
            },
            fire_at: r.next_fire_at.to_jiff(),
            rota_start,
        }));
    }
    let row = sqlx::query!(
        r#"SELECT fire_at, payload->>'text' AS "text!",
                  ARRAY(SELECT jsonb_array_elements_text(COALESCE(payload->'persons', '[]'))::bigint) AS "persons!"
           FROM scheduled_pushes
           WHERE id = $1 AND kind IN ('reminder', 'daily_reminder')
             AND sent_at IS NULL AND failed_at IS NULL"#,
        id
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Stored {
        plan: Plan {
            at: r.fire_at.to_jiff().to_zoned_datetime(tz.clone()).datetime(),
            text: r.text,
            persons: r.persons,
            repeat: Repeat::Once,
            rotate: false,
        },
        fire_at: r.fire_at.to_jiff(),
        rota_start: None,
    }))
}

#[derive(Debug, PartialEq)]
pub enum ReplaceOutcome {
    Replaced(Reminder),
    /// The new plan is a one-off whose time has passed; nothing changed.
    Past,
    /// Sent, cancelled or being sent right now; nothing changed.
    NotPending,
}

/// Turns reminder `id` into `plan`, keeping its number. `was` is the stored
/// fire time `plan` was based on: if the scheduler has moved the reminder on
/// since, changing it could send the same occurrence twice. `keep_rota` is the
/// stored rota start when who-takes-turns did not change, so rewording a
/// reminder doesn't restart the turns.
pub async fn replace(
    pool: &PgPool,
    id: i64,
    was: Timestamp,
    plan: &Plan,
    keep_rota: Option<Date>,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<ReplaceOutcome> {
    let Some(fire_at) = first_fire(plan, now, tz)? else {
        return Ok(ReplaceOutcome::Past);
    };
    let rota_start = match keep_rota.filter(|_| plan.rotate) {
        Some(start) => Some(start),
        None => new_rota_start(plan, fire_at, now, tz)?,
    };
    let mut tx = pool.begin().await?;
    let rules = sqlx::query!(
        "DELETE FROM daily_reminders WHERE id = $1 AND next_fire_at = $2",
        id,
        was.to_sqlx()
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // A claimed row may already be at LINE, so it is left alone.
    let queued = sqlx::query!(
        "DELETE FROM scheduled_pushes
         WHERE id = $1 AND kind IN ('reminder', 'daily_reminder')
           AND sent_at IS NULL AND failed_at IS NULL
           AND (claimed_at IS NULL OR deferred_at IS NOT NULL)",
        id
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if rules + queued == 0 {
        return Ok(ReplaceOutcome::NotPending); // rolls back
    }
    insert(&mut tx, Some(id), plan, fire_at, rota_start).await?;
    tx.commit().await?;
    Ok(ReplaceOutcome::Replaced(
        saved(pool, id, plan, fire_at, rota_start, tz).await?,
    ))
}

/// Inserts the row or rule for `plan`, under `id` or the next free number.
async fn insert(
    tx: &mut sqlx::PgTransaction<'_>,
    id: Option<i64>,
    plan: &Plan,
    fire_at: Timestamp,
    rota_start: Option<Date>,
) -> Result<i64> {
    if plan.repeat == Repeat::Once {
        return Ok(sqlx::query_scalar!(
            "INSERT INTO scheduled_pushes (id, kind, fire_at, payload)
             OVERRIDING SYSTEM VALUE
             VALUES (COALESCE($1, nextval('scheduled_pushes_id_seq')), 'reminder', $2, $3)
             RETURNING id",
            id,
            fire_at.to_sqlx(),
            json!({ "text": plan.text, "persons": plan.persons })
        )
        .fetch_one(&mut **tx)
        .await?);
    }
    let (weekdays, month_day) = plan.repeat.to_columns();
    Ok(sqlx::query_scalar!(
        "INSERT INTO daily_reminders
             (id, local_time, text, next_fire_at, person_ids, rota_start_date, weekdays, month_day)
         VALUES (COALESCE($1, nextval('scheduled_pushes_id_seq')), $2, $3, $4, $5, $6, $7, $8)
         RETURNING id",
        id,
        plan.at.time().to_sqlx(),
        plan.text,
        fire_at.to_sqlx(),
        &plan.persons,
        rota_start.map(|d| d.to_sqlx()) as Option<jiff_sqlx::Date>,
        weekdays.as_deref(),
        month_day
    )
    .fetch_one(&mut **tx)
    .await?)
}

async fn saved(
    pool: &PgPool,
    id: i64,
    plan: &Plan,
    fire_at: Timestamp,
    rota_start: Option<Date>,
    tz: &TimeZone,
) -> Result<Reminder> {
    let on = on_duty(
        &plan.persons,
        &plan.repeat,
        rota_start,
        local_date(fire_at, tz),
    );
    Ok(Reminder {
        id,
        fire_at,
        text: plan.text.clone(),
        repeat: plan.repeat.clone(),
        people: named(&names(pool).await?, &on),
        rotate: rota_start.is_some(),
    })
}

/// When `plan` first fires; `None` for a one-off in the past.
fn first_fire(plan: &Plan, now: Timestamp, tz: &TimeZone) -> Result<Option<Timestamp>> {
    if plan.repeat == Repeat::Once {
        let t = plan.at.to_zoned_datetime(tz.clone())?.timestamp();
        return Ok((t > now).then_some(t));
    }
    next_fire(&plan.repeat, plan.at.time(), plan.at.date(), now, tz).map(Some)
}

/// The rota start for a newly set plan (see [`Plan::rotate`]).
fn new_rota_start(
    plan: &Plan,
    fire_at: Timestamp,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<Option<Date>> {
    if !plan.rotate {
        return Ok(None);
    }
    anyhow::ensure!(
        plan.persons.len() >= 2 && plan.repeat != Repeat::Once,
        "rotation needs two persons and a recurring reminder"
    );
    let today = local_date(now, tz);
    let first = local_date(fire_at, tz);
    Ok(Some(
        if plan.repeat == Repeat::Daily && plan.at.date() <= today {
            today
        } else {
            first
        },
    ))
}

/// Who a recurring reminder mentions on `date`: everyone, or with a rota
/// start the one whose turn it is.
fn on_duty(persons: &[i64], repeat: &Repeat, rota_start: Option<Date>, date: Date) -> Vec<i64> {
    match rota_start {
        Some(start) if !persons.is_empty() => {
            let turn = turns_between(repeat, start, date).rem_euclid(persons.len() as i64);
            vec![persons[turn as usize]]
        }
        _ => persons.to_vec(),
    }
}

/// Occurrences after `start` up to and including `date` (negative if `date`
/// is earlier). Counting occurrences, not days, is what makes people take
/// turns on "Mondays and Wednesdays".
fn turns_between(repeat: &Repeat, start: Date, date: Date) -> i64 {
    let (from, to, sign) = if start <= date {
        (start, date, 1)
    } else {
        (date, start, -1)
    };
    let n = from
        .series(jiff::Span::new().days(1))
        .skip(1)
        .take_while(|d| *d <= to)
        .filter(|d| repeat.falls_on(*d))
        .count();
    sign * n as i64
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

/// The first occurrence strictly after `now`, on or after local date `from`.
fn next_fire(
    repeat: &Repeat,
    at: Time,
    from: Date,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<Timestamp> {
    let mut date = from.max(local_date(now, tz));
    loop {
        if repeat.falls_on(date) {
            let t = local_timestamp(date, at, tz)?;
            if t > now {
                return Ok(t);
            }
        }
        date = date.tomorrow().context("reminder never occurs")?;
    }
}

fn local_timestamp(date: Date, at: Time, tz: &TimeZone) -> Result<Timestamp> {
    Ok(date
        .to_datetime(at)
        .to_zoned_datetime(tz.clone())?
        .timestamp())
}

/// Queues a push for every recurring reminder that is due, and moves the
/// rule to its next occurrence. Delivery, the 23h expiry and the 200-message
/// limit treat the row like a one-off; it is exempt from the monthly
/// reminder cap (decision 2026-12-11, see `quota::REMINDER_KINDS`).
pub async fn enqueue_recurring(pool: &PgPool, now: Timestamp, tz: &TimeZone) -> Result<()> {
    let due = sqlx::query!(
        "SELECT id, local_time, text, next_fire_at, person_ids, rota_start_date, weekdays, month_day
         FROM daily_reminders WHERE next_fire_at <= $1",
        now.to_sqlx()
    )
    .fetch_all(pool)
    .await?;
    let today = local_date(now, tz);
    for rule in due {
        let at = rule.local_time.to_jiff();
        let repeat = Repeat::from_columns(rule.weekdays, rule.month_day)?;
        let next = next_fire(&repeat, at, today, now, tz)?;
        // Queue the latest occurrence at or before `now`, not the stored one:
        // after downtime the missed ones are skipped (no catch-up burst) and
        // today's still goes out if its time has passed. The stored one is
        // itself due, so the search ends there at the latest.
        let mut latest_date = today;
        while !repeat.falls_on(latest_date) || local_timestamp(latest_date, at, tz)? > now {
            latest_date = latest_date.yesterday()?;
        }
        let latest = local_timestamp(latest_date, at, tz)?;
        // The occurrence's own date picks the person, not `now`'s (a 23:59
        // reminder queued just after midnight is still that day's).
        let persons = on_duty(
            &rule.person_ids,
            &repeat,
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

/// Reminders still waiting to be pushed, soonest first: one-offs and
/// recurring rules (at their next occurrence). Deferred one-offs are
/// excluded: the quota guard held them back for good (see [`deferred`]).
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
            repeat: Repeat::Once,
            people: named(&names, &r.persons),
            rotate: false,
        })
        .collect();
    let rules = sqlx::query!(
        "SELECT id, next_fire_at, text, person_ids, rota_start_date, weekdays, month_day
         FROM daily_reminders"
    )
    .fetch_all(pool)
    .await?;
    for r in rules {
        let fire_at = r.next_fire_at.to_jiff();
        let rota_start = r.rota_start_date.map(|d| d.to_jiff());
        let repeat = Repeat::from_columns(r.weekdays, r.month_day)?;
        let on = on_duty(&r.person_ids, &repeat, rota_start, local_date(fire_at, tz));
        out.push(Reminder {
            id: r.id,
            fire_at,
            text: r.text,
            repeat,
            people: named(&names, &on),
            rotate: rota_start.is_some(),
        });
    }
    out.sort_by_key(|r| (r.fire_at, r.id));
    Ok(out)
}

/// What `date` brings, by time of day: every recurring reminder that occurs
/// on it (whether or not it has fired by `now`), with who it mentions that
/// day, and the one-offs still waiting.
pub async fn on_date(
    pool: &PgPool,
    date: Date,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<Vec<Reminder>> {
    let mut out: Vec<Reminder> = upcoming(pool, tz)
        .await?
        .into_iter()
        .filter(|r| r.repeat == Repeat::Once && local_date(r.fire_at, tz) == date)
        .collect();
    let names = names(pool).await?;
    let rules = sqlx::query!(
        "SELECT id, local_time, next_fire_at, text, person_ids, rota_start_date, weekdays, month_day
         FROM daily_reminders"
    )
    .fetch_all(pool)
    .await?;
    for r in rules {
        let repeat = Repeat::from_columns(r.weekdays, r.month_day)?;
        if !repeat.falls_on(date) {
            continue;
        }
        let at = r.local_time.to_jiff();
        let fire_at = local_timestamp(date, at, tz)?;
        // Already past `date`: either it fired then, so it now waits for the
        // very next occurrence, or it only starts later.
        let next = r.next_fire_at.to_jiff();
        if next > fire_at && (fire_at > now || next > next_fire(&repeat, at, date, fire_at, tz)?) {
            continue;
        }
        let rota_start = r.rota_start_date.map(|d| d.to_jiff());
        let on = on_duty(&r.person_ids, &repeat, rota_start, date);
        out.push(Reminder {
            id: r.id,
            fire_at,
            text: r.text,
            repeat,
            people: named(&names, &on),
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
            repeat: Repeat::Once,
            people: Vec::new(),
            rotate: false,
        })
        .collect())
}

/// A tap on a pushed reminder's 完成 button.
#[derive(Debug, PartialEq)]
pub enum DoneOutcome {
    /// `text` was marked done just now.
    Done { text: String },
    /// Someone was first.
    AlreadyDone {
        text: String,
        by: String,
        at: Timestamp,
    },
    /// No such push was sent.
    NotFound,
}

/// Marks pushed reminder row `push_id` done by `person_id`. The first tap
/// counts; later taps hear who did it.
pub async fn complete_push(
    pool: &PgPool,
    push_id: i64,
    person_id: i64,
    now: Timestamp,
) -> Result<DoneOutcome> {
    let done = sqlx::query_scalar!(
        r#"UPDATE scheduled_pushes SET done_at = $3, done_by = $2
           WHERE id = $1 AND sent_at IS NOT NULL AND done_at IS NULL
           RETURNING payload->>'text' AS "text!""#,
        push_id,
        person_id,
        now.to_sqlx()
    )
    .fetch_optional(pool)
    .await?;
    if let Some(text) = done {
        return Ok(DoneOutcome::Done { text });
    }
    let row = sqlx::query!(
        r#"SELECT sp.payload->>'text' AS "text!", sp.done_at AS "done_at!",
                  p.display_name AS "by?"
             FROM scheduled_pushes sp LEFT JOIN persons p ON p.id = sp.done_by
            WHERE sp.id = $1 AND sp.sent_at IS NOT NULL AND sp.done_at IS NOT NULL"#,
        push_id
    )
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some(r) => DoneOutcome::AlreadyDone {
            text: r.text,
            by: r.by.unwrap_or_default(),
            at: r.done_at.to_jiff(),
        },
        None => DoneOutcome::NotFound,
    })
}

/// Deletes a pending reminder, or stops a recurring one (an occurrence already
/// queued keeps its own id). A row currently claimed by the scheduler may
/// still go out; the lease window makes that race short and harmless.
/// The returned reminder carries no `people` (the reply doesn't show them).
pub async fn cancel(pool: &PgPool, id: i64) -> Result<CancelOutcome> {
    let rule = sqlx::query!(
        "DELETE FROM daily_reminders WHERE id = $1
         RETURNING id, next_fire_at, text, weekdays, month_day,
                   rota_start_date IS NOT NULL AS \"rotate!\"",
        id
    )
    .fetch_optional(pool)
    .await?;
    if let Some(r) = rule {
        return Ok(CancelOutcome::Cancelled(Reminder {
            id: r.id,
            fire_at: r.next_fire_at.to_jiff(),
            text: r.text,
            repeat: Repeat::from_columns(r.weekdays, r.month_day)?,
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
            repeat: Repeat::Once,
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

/// Shorthands for tests.
#[cfg(test)]
pub mod testing {
    use super::*;

    pub async fn schedule(
        pool: &PgPool,
        fire_at: Timestamp,
        text: &str,
        persons: &[i64],
    ) -> Result<Reminder> {
        let plan = Plan {
            at: fire_at.to_zoned_datetime(TimeZone::UTC).datetime(),
            text: text.into(),
            persons: persons.into(),
            repeat: Repeat::Once,
            rotate: false,
        };
        let before = fire_at - jiff::SignedDuration::from_secs(1);
        Ok(create(pool, &plan, before, &TimeZone::UTC).await?.unwrap())
    }

    pub async fn schedule_daily(
        pool: &PgPool,
        at: Time,
        text: &str,
        persons: &[i64],
        rotate: bool,
        now: Timestamp,
        tz: &TimeZone,
    ) -> Result<Reminder> {
        let plan = Plan {
            at: local_date(now, tz).to_datetime(at),
            text: text.into(),
            persons: persons.into(),
            repeat: Repeat::Daily,
            rotate,
        };
        Ok(create(pool, &plan, now, tz).await?.unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{schedule, schedule_daily};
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

        let on = |d| on_date(&pool, d, now, &tz);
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
        enqueue_recurring(&pool, "2026-12-12T16:00:30Z".parse().unwrap(), &tz)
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
            .map(|r| (r.text, r.repeat == Repeat::Daily))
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

    fn plan(at: DateTime, persons: &[i64], repeat: Repeat, rotate: bool) -> Plan {
        Plan {
            at,
            text: "倒垃圾".into(),
            persons: persons.into(),
            repeat,
            rotate,
        }
    }

    #[sqlx::test]
    async fn weekly_turns_pass_per_occurrence(pool: PgPool) {
        let tz = taipei();
        let (j, v) = ids(&pool).await;
        // Set Sat 12/12 for Mondays and Wednesdays at 20:00, Jonathan first.
        let now: Timestamp = "2026-12-12T02:00:00Z".parse().unwrap();
        let at = jiff::civil::date(2026, 12, 12).at(20, 0, 0, 0);
        let mon_wed = Repeat::Weekly(vec![Weekday::Monday, Weekday::Wednesday]);
        let r = create(&pool, &plan(at, &[j, v], mon_wed.clone(), true), now, &tz)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.fire_at, "2026-12-14T12:00:00Z".parse().unwrap(), "Monday");
        assert_eq!((r.repeat, r.people), (mon_wed, vec!["Jonathan".to_owned()]));

        for (day, who) in [
            (14, "Jonathan"),
            (16, "Vicky"),
            (21, "Jonathan"),
            (23, "Vicky"),
        ] {
            let on = on_date(&pool, jiff::civil::date(2026, 12, day), now, &tz)
                .await
                .unwrap();
            assert_eq!(on[0].people, [who], "12/{day}");
        }
        let tuesday = jiff::civil::date(2026, 12, 15);
        assert!(on_date(&pool, tuesday, now, &tz).await.unwrap().is_empty());

        // Monday's goes out and the rule moves on to Wednesday.
        enqueue_recurring(&pool, "2026-12-14T12:00:30Z".parse().unwrap(), &tz)
            .await
            .unwrap();
        let next = upcoming(&pool, &tz).await.unwrap();
        let next = next.iter().find(|x| x.id == r.id).unwrap();
        assert_eq!(next.fire_at, "2026-12-16T12:00:00Z".parse().unwrap());
        assert_eq!(next.people, ["Vicky"]);
    }

    #[sqlx::test]
    async fn daily_turns_start_on_the_date_asked_for(pool: PgPool) {
        let tz = taipei();
        let (j, v) = ids(&pool).await;
        // 12/12 10:00, for 08:00: either way the first push is tomorrow's.
        let now: Timestamp = "2026-12-12T02:00:00Z".parse().unwrap();
        for (day, who) in [(12, "Vicky"), (13, "Jonathan")] {
            let at = jiff::civil::date(2026, 12, day).at(8, 0, 0, 0);
            let r = create(&pool, &plan(at, &[j, v], Repeat::Daily, true), now, &tz)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(r.fire_at, "2026-12-13T00:00:00Z".parse().unwrap());
            assert_eq!(r.people, [who], "Jonathan starts on 12/{day}");
        }
    }

    #[sqlx::test]
    async fn a_day_lists_what_fired_but_not_what_starts_later(pool: PgPool) {
        let tz = taipei();
        // 12/12 10:00 Taipei; daily at 20:00 from today, tomorrow, 12/14.
        let morning: Timestamp = "2026-12-12T02:00:00Z".parse().unwrap();
        let mut made = Vec::new();
        for day in [12, 13, 14] {
            let at = jiff::civil::date(2026, 12, day).at(20, 0, 0, 0);
            let plan = plan(at, &[], Repeat::Daily, false);
            let r = create(&pool, &plan, morning, &tz).await.unwrap();
            made.push(r.unwrap().id);
        }
        let today = jiff::civil::date(2026, 12, 12);
        let listed = async |now| -> Vec<i64> {
            let on = on_date(&pool, today, now, &tz).await.unwrap();
            on.into_iter().map(|r| r.id).collect()
        };
        assert_eq!(listed(morning).await, made[..1]);
        // Still listed once it has fired. Tomorrow's can't be told apart from
        // one that fired, but the one from 12/14 can.
        let evening: Timestamp = "2026-12-12T12:00:30Z".parse().unwrap();
        enqueue_recurring(&pool, evening, &tz).await.unwrap();
        assert_eq!(listed(evening).await, made[..2]);
    }

    #[sqlx::test]
    async fn an_edit_never_resends_what_just_went_out(pool: PgPool) {
        let tz = taipei();
        let before: Timestamp = "2026-12-12T11:59:55Z".parse().unwrap();
        let at = jiff::civil::date(2026, 12, 12).at(20, 0, 0, 0);
        let r = create(&pool, &plan(at, &[], Repeat::Daily, false), before, &tz)
            .await
            .unwrap()
            .unwrap();
        let stored = find(&pool, r.id, &tz).await.unwrap().unwrap();
        // The 20:00 push is queued between reading and changing it.
        let after: Timestamp = "2026-12-12T12:00:01Z".parse().unwrap();
        enqueue_recurring(&pool, after, &tz).await.unwrap();
        let out = replace(&pool, r.id, stored.fire_at, &stored.plan, None, before, &tz);
        assert_eq!(out.await.unwrap(), ReplaceOutcome::NotPending);
        let next = find(&pool, r.id, &tz).await.unwrap().unwrap();
        assert_eq!(next.fire_at, "2026-12-13T12:00:00Z".parse().unwrap());
    }

    #[test]
    fn monthly_uses_the_last_day_of_short_months() {
        let on_31st = Repeat::Monthly(31);
        assert!(on_31st.falls_on(jiff::civil::date(2027, 1, 31)));
        assert!(on_31st.falls_on(jiff::civil::date(2027, 2, 28)));
        assert!(!on_31st.falls_on(jiff::civil::date(2027, 1, 28)));
        let now: Timestamp = "2027-02-28T10:00:00Z".parse().unwrap();
        let at = jiff::civil::time(9, 0, 0, 0);
        let from = jiff::civil::date(2027, 2, 1);
        assert_eq!(
            next_fire(&on_31st, at, from, now, &taipei()).unwrap(),
            "2027-03-31T01:00:00Z".parse().unwrap()
        );
    }

    #[sqlx::test]
    async fn replacing_keeps_the_number_and_the_turns(pool: PgPool) {
        let tz = taipei();
        let (j, v) = ids(&pool).await;
        let now: Timestamp = "2026-12-12T02:00:00Z".parse().unwrap();
        let at = jiff::civil::date(2026, 12, 12).at(21, 0, 0, 0);
        let r = create(&pool, &plan(at, &[j, v], Repeat::Daily, true), now, &tz)
            .await
            .unwrap()
            .unwrap();

        // Next day, only the time changes: it is still Vicky's turn.
        let day2: Timestamp = "2026-12-13T02:00:00Z".parse().unwrap();
        let stored = find(&pool, r.id, &tz).await.unwrap().unwrap();
        let mut new = stored.plan.clone();
        new.at = jiff::civil::date(2026, 12, 13).at(22, 0, 0, 0);
        let ReplaceOutcome::Replaced(moved) = replace(
            &pool,
            r.id,
            stored.fire_at,
            &new,
            stored.rota_start,
            day2,
            &tz,
        )
        .await
        .unwrap() else {
            panic!()
        };
        assert_eq!(moved.id, r.id);
        assert_eq!(moved.people, ["Vicky"]);

        // Recurring to one-off and back, same number.
        new.repeat = Repeat::Once;
        new.rotate = false;
        let once = replace(&pool, r.id, moved.fire_at, &new, None, day2, &tz)
            .await
            .unwrap();
        assert!(matches!(once, ReplaceOutcome::Replaced(ref x) if x.id == r.id));
        assert_eq!(
            find(&pool, r.id, &tz).await.unwrap().unwrap().plan.repeat,
            Repeat::Once
        );

        new.at = jiff::civil::date(2026, 12, 1).at(9, 0, 0, 0);
        assert_eq!(
            replace(&pool, r.id, moved.fire_at, &new, None, day2, &tz)
                .await
                .unwrap(),
            ReplaceOutcome::Past
        );
        assert!(find(&pool, r.id, &tz).await.unwrap().is_some(), "unchanged");

        // While the scheduler is sending it, it can't be changed.
        sqlx::query!(
            "UPDATE scheduled_pushes SET claimed_at = now() WHERE id = $1",
            r.id
        )
        .execute(&pool)
        .await
        .unwrap();
        new.at = jiff::civil::date(2026, 12, 20).at(9, 0, 0, 0);
        assert_eq!(
            replace(&pool, r.id, moved.fire_at, &new, None, day2, &tz)
                .await
                .unwrap(),
            ReplaceOutcome::NotPending
        );
    }
}

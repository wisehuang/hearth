//! Daily chores: instances per local date, rota assignment, completion.
//!
//! Callers pass the business-local date (TZ_NAME); every read/complete first
//! ensures that day's instances exist, so nothing depends on a midnight job
//! having run (a restart at 00:05 can't lose a day).

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff::civil::{Date, Time};
use jiff_sqlx::ToSqlx;
use sqlx::PgPool;

/// The business-local calendar date of `now` (what "today" means).
pub fn local_date(now: Timestamp, tz: &jiff::tz::TimeZone) -> Date {
    now.to_zoned_datetime(tz.clone()).date()
}

/// Who is on duty on `date` for an alternating chore: `start_person` on
/// `start_date`, then the next person in `rota` (persons in rota_order) each
/// day, wrapping around. Works for dates before the start too.
pub fn rota_assignee(rota: &[i64], start_date: Date, start_person: i64, date: Date) -> Option<i64> {
    let start_idx = rota.iter().position(|&p| p == start_person)? as i64;
    let days = i64::from(start_date.until(date).ok()?.get_days());
    let len = rota.len() as i64;
    Some(rota[(start_idx + days).rem_euclid(len) as usize])
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChoreStatus {
    pub instance_id: i64,
    pub key: String,
    pub name: String,
    pub date: Date,
    pub due: Time,
    /// Display name; `None` for chores without rotation.
    pub assignee: Option<String>,
    pub done: Option<Done>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub by: String,
    pub at: Timestamp,
}

/// One chore on one date, as [`between`] reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct DayChore {
    pub date: Date,
    pub name: String,
    pub assignee: Option<String>,
    pub done: Option<Done>,
}

#[derive(Debug, PartialEq)]
pub enum CompleteOutcome {
    Completed(ChoreStatus),
    /// Idempotent repeat (second tap, other account): reports who did it.
    AlreadyDone(ChoreStatus),
    /// Not `today`'s (a button in an old 「今天」 bubble), done or not.
    /// Like 刷了, completion only applies to today.
    NotToday(ChoreStatus),
    NotFound,
}

/// Creates `date`'s instance of every chore if missing. Idempotent.
pub async fn ensure_day(pool: &PgPool, date: Date) -> Result<()> {
    let rota = sqlx::query_scalar!("SELECT id FROM persons ORDER BY rota_order")
        .fetch_all(pool)
        .await?;
    let chores =
        sqlx::query!("SELECT id, key, rotation, rota_start_date, rota_start_person_id FROM chores")
            .fetch_all(pool)
            .await?;

    for chore in chores {
        let assignee = if chore.rotation == "alternate_daily" {
            // The chores_rota_anchor CHECK guarantees both are set.
            let start_date = chore
                .rota_start_date
                .with_context(|| format!("chore {} has no rota_start_date", chore.key))?;
            let start_person = chore
                .rota_start_person_id
                .with_context(|| format!("chore {} has no rota_start_person_id", chore.key))?;
            rota_assignee(&rota, start_date.to_jiff(), start_person, date)
        } else {
            None
        };
        sqlx::query!(
            "INSERT INTO chore_instances (chore_id, date, assignee_person_id) VALUES ($1, $2, $3)
             ON CONFLICT (chore_id, date) DO NOTHING",
            chore.id,
            date.to_sqlx(),
            assignee
        )
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// All chores of `date`, ordered by due time.
pub async fn day_status(pool: &PgPool, date: Date) -> Result<Vec<ChoreStatus>> {
    ensure_day(pool, date).await?;
    load(pool, Some(date), None).await
}

/// Every chore on each date `from..=to`, oldest first, with who is (or was)
/// on duty and who did it. Read-only: dates without instances get their
/// rota assignee computed, so looking ahead never freezes a future rota.
pub async fn between(pool: &PgPool, from: Date, to: Date) -> Result<Vec<DayChore>> {
    let persons = sqlx::query!("SELECT id, display_name FROM persons ORDER BY rota_order")
        .fetch_all(pool)
        .await?;
    let rota: Vec<i64> = persons.iter().map(|p| p.id).collect();
    let chores = sqlx::query!(
        "SELECT id, name, rotation, rota_start_date, rota_start_person_id
         FROM chores ORDER BY due_local_time, key"
    )
    .fetch_all(pool)
    .await?;
    let instances = sqlx::query!(
        r#"SELECT ci.chore_id AS "chore_id!", ci.date AS "date!", pa.display_name AS "assignee?",
                  pd.display_name AS "done_by?", ci.done_at
           FROM chore_instances ci
           LEFT JOIN persons pa ON pa.id = ci.assignee_person_id
           LEFT JOIN persons pd ON pd.id = ci.done_by_person_id
           WHERE ci.date BETWEEN $1 AND $2"#,
        from.to_sqlx(),
        to.to_sqlx()
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::new();
    let mut date = from;
    while date <= to {
        for c in &chores {
            let found = instances
                .iter()
                .find(|i| i.chore_id == c.id && i.date.to_jiff() == date);
            let (assignee, done) = match found {
                Some(i) => (
                    i.assignee.clone(),
                    i.done_by.clone().zip(i.done_at).map(|(by, at)| Done {
                        by,
                        at: at.to_jiff(),
                    }),
                ),
                None => {
                    let on_duty = match (
                        c.rotation.as_str(),
                        c.rota_start_date,
                        c.rota_start_person_id,
                    ) {
                        ("alternate_daily", Some(start), Some(first)) => {
                            rota_assignee(&rota, start.to_jiff(), first, date)
                        }
                        _ => None,
                    };
                    let name = on_duty
                        .and_then(|id| persons.iter().find(|p| p.id == id))
                        .map(|p| p.display_name.clone());
                    (name, None)
                }
            };
            out.push(DayChore {
                date,
                name: c.name.clone(),
                assignee,
                done,
            });
        }
        date = date.tomorrow()?;
    }
    Ok(out)
}

/// Takes back `date`'s completion of chore `key`. `false` if it was not done.
pub async fn undo_by_key(pool: &PgPool, date: Date, key: &str) -> Result<bool> {
    Ok(sqlx::query!(
        "UPDATE chore_instances ci SET done_by_person_id = NULL, done_at = NULL
         FROM chores c
         WHERE c.id = ci.chore_id AND c.key = $1 AND ci.date = $2 AND ci.done_at IS NOT NULL",
        key,
        date.to_sqlx()
    )
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// Marks `date`'s instance of chore `key` done by `person_id` at `at`.
pub async fn complete_by_key(
    pool: &PgPool,
    date: Date,
    key: &str,
    person_id: i64,
    at: Timestamp,
) -> Result<CompleteOutcome> {
    ensure_day(pool, date).await?;
    let id = sqlx::query_scalar!(
        "SELECT ci.id FROM chore_instances ci JOIN chores c ON c.id = ci.chore_id
         WHERE c.key = $1 AND ci.date = $2",
        key,
        date.to_sqlx()
    )
    .fetch_optional(pool)
    .await?;
    match id {
        Some(id) => complete_instance(pool, id, date, person_id, at).await,
        None => Ok(CompleteOutcome::NotFound),
    }
}

/// Marks one instance done (the Flex "完成" button) if it belongs to
/// `today`. The `done_at IS NULL` guard makes concurrent taps safe: exactly
/// one wins, the rest see `AlreadyDone` with the winner's name and time.
pub async fn complete_instance(
    pool: &PgPool,
    instance_id: i64,
    today: Date,
    person_id: i64,
    at: Timestamp,
) -> Result<CompleteOutcome> {
    let updated = sqlx::query!(
        "UPDATE chore_instances SET done_by_person_id = $2, done_at = $3
         WHERE id = $1 AND date = $4 AND done_at IS NULL",
        instance_id,
        person_id,
        at.to_sqlx(),
        today.to_sqlx()
    )
    .execute(pool)
    .await?
    .rows_affected();

    let status = load(pool, None, Some(instance_id)).await?.pop();
    Ok(match (status, updated) {
        (None, _) => CompleteOutcome::NotFound,
        (Some(s), 1) => CompleteOutcome::Completed(s),
        // Checked first: an old bubble's tap must not read as today's status.
        (Some(s), _) if s.date != today => CompleteOutcome::NotToday(s),
        (Some(s), _) => CompleteOutcome::AlreadyDone(s),
    })
}

/// Instances filtered by date and/or id (NULL filter = no filter).
async fn load(pool: &PgPool, date: Option<Date>, id: Option<i64>) -> Result<Vec<ChoreStatus>> {
    let rows = sqlx::query!(
        r#"SELECT ci.id, c.key, c.name, ci.date, c.due_local_time,
                  pa.display_name AS "assignee?", pd.display_name AS "done_by?", ci.done_at
           FROM chore_instances ci
           JOIN chores c ON c.id = ci.chore_id
           LEFT JOIN persons pa ON pa.id = ci.assignee_person_id
           LEFT JOIN persons pd ON pd.id = ci.done_by_person_id
           WHERE ($1::date IS NULL OR ci.date = $1) AND ($2::bigint IS NULL OR ci.id = $2)
           ORDER BY ci.date, c.due_local_time, c.key"#,
        date.map(ToSqlx::to_sqlx) as Option<jiff_sqlx::Date>,
        id
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| ChoreStatus {
            instance_id: r.id,
            key: r.key,
            name: r.name,
            date: r.date.to_jiff(),
            due: r.due_local_time.to_jiff(),
            assignee: r.assignee,
            // The table CHECK keeps done_by and done_at set together.
            done: r.done_by.zip(r.done_at).map(|(by, at)| Done {
                by,
                at: at.to_jiff(),
            }),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    const AT: Timestamp = Timestamp::constant(1_797_076_800, 0); // 2026-12-12T12:00:00Z
    const J: i64 = 1;
    const V: i64 = 2;

    #[test]
    fn rota_alternates_from_anchor_across_month_and_year_ends() {
        let rota = [J, V];
        let start = date(2026, 12, 12);
        let on = |d| rota_assignee(&rota, start, V, d);
        assert_eq!(on(date(2026, 12, 12)), Some(V));
        assert_eq!(on(date(2026, 12, 13)), Some(J));
        assert_eq!(on(date(2026, 12, 31)), Some(J)); // 19 days later
        assert_eq!(on(date(2027, 1, 1)), Some(V), "no repeat across month end");
        assert_eq!(on(date(2026, 12, 11)), Some(J), "dates before the anchor");
        // 2028 is a leap year: Feb 28 -> 29 -> Mar 1 still alternates.
        let a = on(date(2028, 2, 28));
        assert_ne!(a, on(date(2028, 2, 29)));
        assert_eq!(a, on(date(2028, 3, 1)));
    }

    #[test]
    fn rota_with_unknown_start_person_assigns_nobody() {
        assert_eq!(
            rota_assignee(&[J, V], date(2026, 12, 12), 99, date(2026, 12, 12)),
            None
        );
    }

    async fn person_id(pool: &PgPool, slug: &str) -> i64 {
        sqlx::query_scalar!("SELECT id FROM persons WHERE slug = $1", slug)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn only_brush_is_seeded_and_vicky_starts(pool: PgPool) {
        let day = day_status(&pool, date(2026, 12, 12)).await.unwrap();
        assert_eq!(day.len(), 1, "walks are not tracked");
        assert_eq!(day[0].key, "brush");
        assert_eq!(day[0].due, jiff::civil::time(21, 30, 0, 0));
        assert_eq!(day[0].assignee.as_deref(), Some("Vicky"));
        assert_eq!(day[0].done, None);

        let next = day_status(&pool, date(2026, 12, 13)).await.unwrap();
        assert_eq!(next[0].assignee.as_deref(), Some("Jonathan"));
    }

    #[sqlx::test]
    async fn ensure_day_is_idempotent(pool: PgPool) {
        let d = date(2026, 12, 12);
        ensure_day(&pool, d).await.unwrap();
        ensure_day(&pool, d).await.unwrap();
        assert_eq!(day_status(&pool, d).await.unwrap().len(), 1);
    }

    #[sqlx::test]
    async fn completion_records_person_and_is_idempotent(pool: PgPool) {
        let d = date(2026, 12, 12);
        let jonathan = person_id(&pool, "jonathan").await;
        let vicky = person_id(&pool, "vicky").await;

        // Anyone may do it, not just the assignee.
        let CompleteOutcome::Completed(s) = complete_by_key(&pool, d, "brush", jonathan, AT)
            .await
            .unwrap()
        else {
            panic!("first completion should win");
        };
        assert_eq!(s.done.as_ref().unwrap().by, "Jonathan");

        // Second tap from the other person: reports the original completion.
        let again = complete_instance(&pool, s.instance_id, d, vicky, AT)
            .await
            .unwrap();
        let CompleteOutcome::AlreadyDone(a) = again else {
            panic!("expected AlreadyDone")
        };
        assert_eq!(a.done, s.done, "unchanged by the repeat");
    }

    #[sqlx::test]
    async fn old_days_cannot_be_completed(pool: PgPool) {
        let jonathan = person_id(&pool, "jonathan").await;
        let yesterday = day_status(&pool, date(2026, 12, 11)).await.unwrap();
        let id = yesterday[0].instance_id;
        let out = complete_instance(&pool, id, date(2026, 12, 12), jonathan, AT)
            .await
            .unwrap();
        assert!(matches!(out, CompleteOutcome::NotToday(s) if s.done.is_none()));

        // Done yesterday: still NotToday, so the reply can't suggest today is done.
        let y = date(2026, 12, 11);
        complete_instance(&pool, id, y, jonathan, AT).await.unwrap();
        let out = complete_instance(&pool, id, date(2026, 12, 12), jonathan, AT)
            .await
            .unwrap();
        assert!(matches!(out, CompleteOutcome::NotToday(s) if s.done.is_some()));
    }

    #[sqlx::test]
    async fn unknown_chore_or_instance_is_not_found(pool: PgPool) {
        let jonathan = person_id(&pool, "jonathan").await;
        let d = date(2026, 12, 12);
        assert_eq!(
            complete_by_key(&pool, d, "walk_am", jonathan, AT)
                .await
                .unwrap(),
            CompleteOutcome::NotFound
        );
        assert_eq!(
            complete_instance(&pool, 999_999, d, jonathan, AT)
                .await
                .unwrap(),
            CompleteOutcome::NotFound
        );
    }

    #[sqlx::test]
    async fn vet_reminder_is_scheduled_for_taipei_evening(pool: PgPool) {
        let row = sqlx::query!("SELECT kind, fire_at, payload FROM scheduled_pushes")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.kind, "reminder");
        // 18:00 Asia/Taipei (UTC+8) = 10:00 UTC.
        assert_eq!(
            row.fire_at.to_jiff(),
            "2026-12-18T10:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(row.payload["text"], "記得帶維妮去看醫生");
    }

    #[sqlx::test]
    async fn looking_ahead_is_read_only_and_completion_can_be_undone(pool: PgPool) {
        let v = person_id(&pool, "vicky").await;
        let day = date(2026, 12, 12);
        complete_by_key(&pool, day, "brush", v, AT).await.unwrap();
        let days = between(&pool, day, date(2026, 12, 14)).await.unwrap();
        let who: Vec<_> = days
            .iter()
            .map(|d| d.assignee.as_deref().unwrap())
            .collect();
        assert_eq!(who, ["Vicky", "Jonathan", "Vicky"]);
        assert_eq!(days[0].done.as_ref().unwrap().by, "Vicky");
        assert_eq!(days[1].done, None);
        let rows = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!" FROM chore_instances"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "no instance created for a future date");

        assert!(undo_by_key(&pool, day, "brush").await.unwrap());
        assert!(!undo_by_key(&pool, day, "brush").await.unwrap());
        assert_eq!(day_status(&pool, day).await.unwrap()[0].done, None);
    }
}

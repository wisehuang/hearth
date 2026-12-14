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
    pub chore_id: i64,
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
    pub chore_id: i64,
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
    let chores = sqlx::query!(
        "SELECT id, key, rotation, rota_start_date, rota_start_person_id
             FROM chores WHERE archived_at IS NULL"
    )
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
/// A removed chore appears only on the dates it has an instance.
pub async fn between(pool: &PgPool, from: Date, to: Date) -> Result<Vec<DayChore>> {
    let persons = sqlx::query!("SELECT id, display_name FROM persons ORDER BY rota_order")
        .fetch_all(pool)
        .await?;
    let rota: Vec<i64> = persons.iter().map(|p| p.id).collect();
    let chores = sqlx::query!(
        r#"SELECT id, name, rotation, rota_start_date, rota_start_person_id,
                  archived_at IS NOT NULL AS "archived!"
           FROM chores ORDER BY due_local_time, id"#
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
                // A removed chore keeps its history, and nothing more.
                None if c.archived => continue,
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
                chore_id: c.id,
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

/// A chore as it is set up (not one day of it).
#[derive(Debug, Clone, PartialEq)]
pub struct Chore {
    pub id: i64,
    pub name: String,
    pub due: Time,
    /// Pushed 15 minutes past due if still open.
    pub remind_if_undone: bool,
    /// Members take turns daily, in rota order; otherwise anyone does it.
    pub rotates: bool,
}

/// A chore to add. With `first`, members take turns from that person on
/// `today`; without, anyone does it.
#[derive(Debug, Clone, PartialEq)]
pub struct NewChore {
    pub name: String,
    pub due: Time,
    pub remind_if_undone: bool,
    pub first: Option<i64>,
}

/// What to change about a chore; `None` leaves it as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChoreChange {
    pub name: Option<String>,
    pub due: Option<Time>,
    pub remind_if_undone: Option<bool>,
    /// `Some(Some(p))`: take turns with `p` on duty today (today's open
    /// instance is reassigned too). `Some(None)`: anyone does it from now.
    pub rota: Option<Option<i64>>,
}

#[derive(Debug, PartialEq)]
pub enum ChoreOutcome {
    Done(Chore),
    /// Another active chore already has this name.
    NameTaken,
    NotFound,
}

/// Active chores, by due time.
pub async fn active(pool: &PgPool) -> Result<Vec<Chore>> {
    let rows = sqlx::query!(
        "SELECT id, name, due_local_time, remind_if_undone, rotation FROM chores
         WHERE archived_at IS NULL ORDER BY due_local_time, id"
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Chore {
            id: r.id,
            name: r.name,
            due: r.due_local_time.to_jiff(),
            remind_if_undone: r.remind_if_undone,
            rotates: r.rotation == "alternate_daily",
        })
        .collect())
}

/// One active chore.
pub async fn find(pool: &PgPool, id: i64) -> Result<Option<Chore>> {
    Ok(active(pool).await?.into_iter().find(|c| c.id == id))
}

fn rotation(first: Option<i64>) -> &'static str {
    if first.is_some() {
        "alternate_daily"
    } else {
        "none"
    }
}

/// Adds a chore; today's instance is created at once, so it shows in
/// 「今天」 right away.
pub async fn add(pool: &PgPool, new: &NewChore, today: Date) -> Result<ChoreOutcome> {
    let mut tx = pool.begin().await?;
    // `key` is only for code that names a chore; ours get one from the id.
    let id = sqlx::query_scalar!(
        "INSERT INTO chores (key, name, due_local_time, remind_if_undone, rotation,
                             rota_start_date, rota_start_person_id)
         VALUES (gen_random_uuid()::text, $1, $2, $3, $4, $5, $6)
         ON CONFLICT (name) WHERE archived_at IS NULL DO NOTHING
         RETURNING id",
        new.name,
        new.due.to_sqlx(),
        new.remind_if_undone,
        rotation(new.first),
        new.first.map(|_| today.to_sqlx()) as Option<jiff_sqlx::Date>,
        new.first
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(id) = id else {
        return Ok(ChoreOutcome::NameTaken);
    };
    sqlx::query!("UPDATE chores SET key = 'chore_' || id WHERE id = $1", id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    ensure_day(pool, today).await?;
    Ok(match find(pool, id).await? {
        Some(c) => ChoreOutcome::Done(c),
        None => ChoreOutcome::NotFound,
    })
}

/// Changes an active chore. Done days keep who was on duty.
pub async fn edit(
    pool: &PgPool,
    id: i64,
    change: &ChoreChange,
    today: Date,
) -> Result<ChoreOutcome> {
    ensure_day(pool, today).await?;
    let mut tx = pool.begin().await?;
    let (rota_set, first) = match change.rota {
        None => (false, None),
        Some(first) => (true, first),
    };
    let updated = sqlx::query!(
        "UPDATE chores SET
             name = COALESCE($2, name),
             due_local_time = COALESCE($3, due_local_time),
             remind_if_undone = COALESCE($4, remind_if_undone),
             rotation = CASE WHEN $5 THEN $6 ELSE rotation END,
             rota_start_date = CASE WHEN $5 THEN $7 ELSE rota_start_date END,
             rota_start_person_id = CASE WHEN $5 THEN $8 ELSE rota_start_person_id END
         WHERE id = $1 AND archived_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM chores o
                           WHERE o.name = $2 AND o.id <> $1 AND o.archived_at IS NULL)",
        id,
        change.name,
        change.due.map(ToSqlx::to_sqlx) as Option<jiff_sqlx::Time>,
        change.remind_if_undone,
        rota_set,
        rotation(first),
        first.map(|_| today.to_sqlx()) as Option<jiff_sqlx::Date>,
        first
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated == 0 {
        drop(tx);
        return Ok(match find(pool, id).await? {
            Some(_) => ChoreOutcome::NameTaken,
            None => ChoreOutcome::NotFound,
        });
    }
    if rota_set {
        sqlx::query!(
            "UPDATE chore_instances SET assignee_person_id = $3
             WHERE chore_id = $1 AND date = $2 AND done_at IS NULL",
            id,
            today.to_sqlx(),
            first
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(match find(pool, id).await? {
        Some(c) => ChoreOutcome::Done(c),
        None => ChoreOutcome::NotFound,
    })
}

/// Removes a chore from today on. Days already done stay in its history;
/// today's open instance goes, so it is neither shown nor reminded.
pub async fn archive(pool: &PgPool, id: i64, today: Date, now: Timestamp) -> Result<Option<Chore>> {
    let Some(chore) = find(pool, id).await? else {
        return Ok(None);
    };
    let mut tx = pool.begin().await?;
    let archived = sqlx::query!(
        "UPDATE chores SET archived_at = $2 WHERE id = $1 AND archived_at IS NULL",
        id,
        now.to_sqlx()
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query!(
        "DELETE FROM chore_instances WHERE chore_id = $1 AND date >= $2 AND done_at IS NULL",
        id,
        today.to_sqlx()
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((archived == 1).then_some(chore))
}

/// Takes back `date`'s completion of chore `chore_id`. `false` if it was not
/// done.
pub async fn undo(pool: &PgPool, date: Date, chore_id: i64) -> Result<bool> {
    Ok(sqlx::query!(
        "UPDATE chore_instances SET done_by_person_id = NULL, done_at = NULL
         WHERE chore_id = $1 AND date = $2 AND done_at IS NOT NULL",
        chore_id,
        date.to_sqlx()
    )
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// Marks `date`'s instance of chore `chore_id` done by `person_id` at `at`.
/// `NotFound` for an unknown or removed chore.
pub async fn complete(
    pool: &PgPool,
    date: Date,
    chore_id: i64,
    person_id: i64,
    at: Timestamp,
) -> Result<CompleteOutcome> {
    ensure_day(pool, date).await?;
    let id = sqlx::query_scalar!(
        "SELECT ci.id FROM chore_instances ci JOIN chores c ON c.id = ci.chore_id
         WHERE c.id = $1 AND ci.date = $2 AND c.archived_at IS NULL",
        chore_id,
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

/// Instances filtered by date (active chores only) and/or id (any chore).
/// A NULL filter is no filter.
async fn load(pool: &PgPool, date: Option<Date>, id: Option<i64>) -> Result<Vec<ChoreStatus>> {
    let rows = sqlx::query!(
        r#"SELECT ci.id, c.id AS chore_id, c.key, c.name, ci.date, c.due_local_time,
                  pa.display_name AS "assignee?", pd.display_name AS "done_by?", ci.done_at
           FROM chore_instances ci
           JOIN chores c ON c.id = ci.chore_id
           LEFT JOIN persons pa ON pa.id = ci.assignee_person_id
           LEFT JOIN persons pd ON pd.id = ci.done_by_person_id
           WHERE ($1::date IS NULL OR (ci.date = $1 AND c.archived_at IS NULL))
             AND ($2::bigint IS NULL OR ci.id = $2)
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
            chore_id: r.chore_id,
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
    /// The seeded 維妮刷牙 (after walk_am and walk_pm, since removed).
    const BRUSH: i64 = 3;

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
        assert_eq!(day[0].chore_id, BRUSH);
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
        let CompleteOutcome::Completed(s) = complete(&pool, d, BRUSH, jonathan, AT).await.unwrap()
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
            complete(&pool, d, 1, jonathan, AT).await.unwrap(),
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
        complete(&pool, day, BRUSH, v, AT).await.unwrap();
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

        assert!(undo(&pool, day, BRUSH).await.unwrap());
        assert!(!undo(&pool, day, BRUSH).await.unwrap());
        assert_eq!(day_status(&pool, day).await.unwrap()[0].done, None);
    }

    #[sqlx::test]
    async fn chores_are_added_edited_and_removed(pool: PgPool) {
        let (j, v) = (
            person_id(&pool, "jonathan").await,
            person_id(&pool, "vicky").await,
        );
        let today = date(2026, 12, 12);
        let dishes = NewChore {
            name: "洗碗".into(),
            due: jiff::civil::time(20, 0, 0, 0),
            remind_if_undone: true,
            first: Some(j),
        };
        let ChoreOutcome::Done(c) = add(&pool, &dishes, today).await.unwrap() else {
            panic!("added")
        };
        assert!(c.rotates);
        assert_eq!(
            add(&pool, &dishes, today).await.unwrap(),
            ChoreOutcome::NameTaken
        );

        // Today's instance exists at once; the rota runs from the speaker today.
        let day = day_status(&pool, today).await.unwrap();
        assert_eq!(day.len(), 2);
        let mine = day.iter().find(|s| s.chore_id == c.id).unwrap();
        assert_eq!(mine.assignee.as_deref(), Some("Jonathan"));
        let ahead = between(&pool, date(2026, 12, 13), date(2026, 12, 13))
            .await
            .unwrap();
        let tomorrow = ahead.iter().find(|d| d.chore_id == c.id).unwrap();
        assert_eq!(tomorrow.assignee.as_deref(), Some("Vicky"));

        // Re-anchoring moves today's open instance to the new person.
        let change = ChoreChange {
            due: Some(jiff::civil::time(21, 0, 0, 0)),
            rota: Some(Some(v)),
            ..Default::default()
        };
        let ChoreOutcome::Done(e) = edit(&pool, c.id, &change, today).await.unwrap() else {
            panic!("edited")
        };
        assert_eq!(e.due, jiff::civil::time(21, 0, 0, 0));
        let day = day_status(&pool, today).await.unwrap();
        let mine = day.iter().find(|s| s.chore_id == c.id).unwrap();
        assert_eq!(mine.assignee.as_deref(), Some("Vicky"));

        // Anyone: no assignee from now on.
        let anyone = ChoreChange {
            rota: Some(None),
            ..Default::default()
        };
        edit(&pool, c.id, &anyone, today).await.unwrap();
        let day = day_status(&pool, today).await.unwrap();
        assert_eq!(
            day.iter().find(|s| s.chore_id == c.id).unwrap().assignee,
            None
        );

        // A name another chore has is refused.
        let clash = ChoreChange {
            name: Some("維妮刷牙".into()),
            ..Default::default()
        };
        assert_eq!(
            edit(&pool, c.id, &clash, today).await.unwrap(),
            ChoreOutcome::NameTaken
        );
        assert_eq!(
            edit(&pool, 999, &anyone, today).await.unwrap(),
            ChoreOutcome::NotFound
        );

        // Done yesterday, removed today: history stays, today goes.
        let yesterday = date(2026, 12, 11);
        complete(&pool, yesterday, c.id, j, AT).await.unwrap();
        let removed = archive(&pool, c.id, today, AT).await.unwrap();
        assert_eq!(removed.map(|r| r.name), Some("洗碗".into()));
        assert_eq!(archive(&pool, c.id, today, AT).await.unwrap(), None);
        assert_eq!(day_status(&pool, today).await.unwrap().len(), 1);
        assert_eq!(
            complete(&pool, today, c.id, j, AT).await.unwrap(),
            CompleteOutcome::NotFound
        );
        let past = between(&pool, yesterday, date(2026, 12, 13)).await.unwrap();
        let kept: Vec<_> = past.iter().filter(|d| d.chore_id == c.id).collect();
        assert_eq!(kept.len(), 1, "only the day it was done");
        assert_eq!(kept[0].date, yesterday);

        // The name is free again.
        assert!(matches!(
            add(&pool, &dishes, today).await.unwrap(),
            ChoreOutcome::Done(_)
        ));
    }
}

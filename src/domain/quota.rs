//! Monthly push budget. LINE's free plan allows 200 messages a month, and a
//! push to the group costs one per member; replies are free.

use anyhow::Result;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use sqlx::PgPool;

pub const MONTHLY_FREE_MESSAGES: i64 = 200;
/// PLAN §4.6: from this usage on, only the daily summary is pushed.
pub const SOFT_LIMIT: i64 = 180;
/// Decision 2026-12-11: at most this many reminder pushes a month.
pub const MONTHLY_REMINDER_PUSHES: i64 = 30;

/// Push kinds that count as reminders (capped, deferrable).
pub const REMINDER_KINDS: [&str; 2] = ["reminder", "chore_reminder"];

#[derive(Debug, PartialEq)]
pub enum Gate {
    Send,
    /// Hold back (fold into the next daily summary) for this reason.
    Defer(&'static str),
}

/// Whether a push of `kind` costing `recipients` messages may go out, given
/// `used` messages and `reminders_sent` reminder pushes so far this month.
/// The free allowance is never exceeded; the summary is exempt from the
/// soft limit and the reminder cap since it is where deferred items go.
pub fn gate(kind: &str, recipients: i64, used: i64, reminders_sent: i64) -> Gate {
    if used + recipients > MONTHLY_FREE_MESSAGES {
        return Gate::Defer("monthly free messages exhausted");
    }
    if kind == "summary" {
        return Gate::Send;
    }
    if used + recipients > SOFT_LIMIT {
        return Gate::Defer("soft limit reached; only the summary is pushed");
    }
    if REMINDER_KINDS.contains(&kind) && reminders_sent >= MONTHLY_REMINDER_PUSHES {
        return Gate::Defer("monthly reminder cap reached");
    }
    Gate::Send
}

/// Reminder pushes (not messages) sent this month.
pub async fn reminders_this_month(pool: &PgPool, tz: &TimeZone, now: Timestamp) -> Result<i64> {
    let since = month_start(tz, now)?;
    Ok(sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "n!" FROM push_log WHERE sent_at >= $1 AND kind = ANY($2)"#,
        jiff_sqlx::ToSqlx::to_sqlx(since),
        &REMINDER_KINDS.map(String::from)[..]
    )
    .fetch_one(pool)
    .await?)
}

fn month_start(tz: &TimeZone, now: Timestamp) -> Result<Timestamp> {
    Ok(now
        .to_zoned_datetime(tz.clone())
        .date()
        .first_of_month()
        .to_zoned_datetime(tz.clone())?
        .timestamp())
}

/// Messages we pushed this calendar month (business time zone), per our own
/// `push_log`. LINE's own counter is approximate and also includes Official
/// Account Manager sends, so both are shown to users.
pub async fn used_this_month(pool: &PgPool, tz: &TimeZone, now: Timestamp) -> Result<i64> {
    let month_start = month_start(tz, now)?;
    let used = sqlx::query_scalar!(
        r#"SELECT COALESCE(SUM(recipients), 0)::bigint AS "used!" FROM push_log WHERE sent_at >= $1"#,
        jiff_sqlx::ToSqlx::to_sqlx(month_start)
    )
    .fetch_one(pool)
    .await?;
    Ok(used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_rules() {
        assert_eq!(gate("reminder", 4, 0, 0), Gate::Send);
        assert_eq!(
            gate("reminder", 4, 0, 30),
            Gate::Defer("monthly reminder cap reached")
        );
        assert!(
            matches!(gate("chore_reminder", 4, 177, 0), Gate::Defer(_)),
            "181 > soft limit"
        );
        assert_eq!(
            gate("chore_reminder", 4, 176, 0),
            Gate::Send,
            "exactly 180 is fine"
        );
        assert_eq!(
            gate("summary", 4, 190, 99),
            Gate::Send,
            "summary ignores soft limit and cap"
        );
        assert!(
            matches!(gate("summary", 4, 197, 0), Gate::Defer(_)),
            "never above 200"
        );
    }

    #[sqlx::test]
    async fn counts_only_this_taipei_month(pool: PgPool) {
        // 2026-12-01 00:30 Taipei is still November in UTC: must count.
        // 2026-11-30 23:30 Taipei is last month: must not.
        sqlx::query!(
            "INSERT INTO push_log (sent_at, kind, recipients) VALUES
                ('2026-11-30 16:30:00+00', 'reminder', 2),
                ('2026-11-30 15:30:00+00', 'reminder', 2),
                ('2026-12-10 01:00:00+00', 'summary', 2)"
        )
        .execute(&pool)
        .await
        .unwrap();
        let tz = TimeZone::get("Asia/Taipei").unwrap();
        let now: Timestamp = "2026-12-11T03:00:00Z".parse().unwrap();
        assert_eq!(used_this_month(&pool, &tz, now).await.unwrap(), 4);
        // Reminder pushes counted by row, summaries excluded.
        assert_eq!(reminders_this_month(&pool, &tz, now).await.unwrap(), 1);
    }
}

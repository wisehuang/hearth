//! Monthly push budget. LINE's free plan allows 200 messages a month, and a
//! push to the group costs one per member; replies are free.

use anyhow::Result;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use sqlx::PgPool;

pub const MONTHLY_FREE_MESSAGES: i64 = 200;

/// Messages we pushed this calendar month (business time zone), per our own
/// `push_log`. LINE's own counter is approximate and also includes Official
/// Account Manager sends, so both are shown to users.
pub async fn used_this_month(pool: &PgPool, tz: &TimeZone, now: Timestamp) -> Result<i64> {
    let month_start = now
        .to_zoned_datetime(tz.clone())
        .date()
        .first_of_month()
        .to_zoned_datetime(tz.clone())?
        .timestamp();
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
    }
}

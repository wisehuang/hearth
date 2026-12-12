//! Shared memo list. Memos are addressed by DB id (shown as #id), not list
//! position, so a number someone read stays valid while the other person
//! adds or completes memos.

use anyhow::Result;
use jiff::Timestamp;
use jiff_sqlx::ToSqlx;
use sqlx::PgPool;

#[derive(Debug, Clone, PartialEq)]
pub struct Memo {
    pub id: i64,
    pub text: String,
    /// Display name of the creator.
    pub created_by: String,
    pub created_at: Timestamp,
}

#[derive(Debug, PartialEq)]
pub enum CompleteOutcome {
    Completed(Memo),
    AlreadyDone(Memo),
    NotFound,
}

/// Adds a memo; `None` if the text is blank after trimming.
pub async fn add(pool: &PgPool, text: &str, person_id: i64) -> Result<Option<Memo>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let id = sqlx::query_scalar!(
        "INSERT INTO memos (text, created_by_person_id) VALUES ($1, $2) RETURNING id",
        text,
        person_id
    )
    .fetch_one(pool)
    .await?;
    Ok(load(pool, Some(id), false).await?.pop())
}

/// Open memos, oldest first.
pub async fn open(pool: &PgPool) -> Result<Vec<Memo>> {
    load(pool, None, true).await
}

pub async fn complete(pool: &PgPool, id: i64) -> Result<CompleteOutcome> {
    let updated = sqlx::query!(
        "UPDATE memos SET done_at = now() WHERE id = $1 AND done_at IS NULL",
        id
    )
    .execute(pool)
    .await?
    .rows_affected();
    let memo = load(pool, Some(id), false).await?.pop();
    Ok(match (memo, updated) {
        (None, _) => CompleteOutcome::NotFound,
        (Some(m), 1) => CompleteOutcome::Completed(m),
        (Some(m), _) => CompleteOutcome::AlreadyDone(m),
    })
}

/// Puts a completed memo back on the list; `None` if there is no such memo.
/// Reopening an open memo changes nothing.
pub async fn reopen(pool: &PgPool, id: i64) -> Result<Option<Memo>> {
    sqlx::query!("UPDATE memos SET done_at = NULL WHERE id = $1", id)
        .execute(pool)
        .await?;
    Ok(load(pool, Some(id), false).await?.pop())
}

/// Rewords a memo; `None` if there is no such memo.
pub async fn edit(pool: &PgPool, id: i64, text: &str) -> Result<Option<Memo>> {
    sqlx::query!("UPDATE memos SET text = $2 WHERE id = $1", id, text)
        .execute(pool)
        .await?;
    Ok(load(pool, Some(id), false).await?.pop())
}

/// Memos completed at or after `since`, latest first (at most `limit`), so a
/// completion can be taken back without knowing its number.
pub async fn completed_since(pool: &PgPool, since: Timestamp, limit: i64) -> Result<Vec<Memo>> {
    let rows = sqlx::query!(
        "SELECT m.id, m.text, p.display_name, m.created_at
         FROM memos m JOIN persons p ON p.id = m.created_by_person_id
         WHERE m.done_at >= $1 ORDER BY m.done_at DESC, m.id DESC LIMIT $2",
        since.to_sqlx(),
        limit
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Memo {
            id: r.id,
            text: r.text,
            created_by: r.display_name,
            created_at: r.created_at.to_jiff(),
        })
        .collect())
}

async fn load(pool: &PgPool, id: Option<i64>, only_open: bool) -> Result<Vec<Memo>> {
    let rows = sqlx::query!(
        "SELECT m.id, m.text, p.display_name, m.created_at
         FROM memos m JOIN persons p ON p.id = m.created_by_person_id
         WHERE ($1::bigint IS NULL OR m.id = $1) AND (NOT $2 OR m.done_at IS NULL)
         ORDER BY m.created_at, m.id",
        id,
        only_open
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Memo {
            id: r.id,
            text: r.text,
            created_by: r.display_name,
            created_at: r.created_at.to_jiff(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn person_id(pool: &PgPool, slug: &str) -> i64 {
        sqlx::query_scalar!("SELECT id FROM persons WHERE slug = $1", slug)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn add_list_complete(pool: PgPool) {
        let j = person_id(&pool, "jonathan").await;
        let v = person_id(&pool, "vicky").await;
        let a = add(&pool, "  買飼料 ", j).await.unwrap().unwrap();
        let b = add(&pool, "繳電費", v).await.unwrap().unwrap();
        assert_eq!(a.text, "買飼料", "trimmed");
        assert_eq!(a.created_by, "Jonathan");

        let ids: Vec<i64> = open(&pool).await.unwrap().iter().map(|m| m.id).collect();
        assert_eq!(ids, [a.id, b.id], "oldest first");

        assert!(matches!(
            complete(&pool, a.id).await.unwrap(),
            CompleteOutcome::Completed(_)
        ));
        assert!(matches!(
            complete(&pool, a.id).await.unwrap(),
            CompleteOutcome::AlreadyDone(_)
        ));
        let ids: Vec<i64> = open(&pool).await.unwrap().iter().map(|m| m.id).collect();
        assert_eq!(
            ids,
            [b.id],
            "completed memo leaves the list, ids stay stable"
        );
    }

    #[sqlx::test]
    async fn edit_and_reopen(pool: PgPool) {
        let j = person_id(&pool, "jonathan").await;
        let m = add(&pool, "買飼料", j).await.unwrap().unwrap();
        let edited = edit(&pool, m.id, "買貓砂").await.unwrap().unwrap();
        assert_eq!(edited.text, "買貓砂");

        complete(&pool, m.id).await.unwrap();
        let recent = completed_since(&pool, m.created_at, 5).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert!(open(&pool).await.unwrap().is_empty());
        reopen(&pool, m.id).await.unwrap().unwrap();
        assert_eq!(open(&pool).await.unwrap()[0].id, m.id);

        assert_eq!(edit(&pool, 424242, "x").await.unwrap(), None);
        assert_eq!(reopen(&pool, 424242).await.unwrap(), None);
    }

    #[sqlx::test]
    async fn blank_and_unknown(pool: PgPool) {
        let j = person_id(&pool, "jonathan").await;
        assert_eq!(add(&pool, "   ", j).await.unwrap(), None);
        assert_eq!(
            complete(&pool, 424242).await.unwrap(),
            CompleteOutcome::NotFound
        );
    }
}

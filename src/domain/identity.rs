//! PLAN §8: map LINE accounts to persons. Binding is ours to decide, never
//! inferred: an account binds itself once (`我是 <slug>`), and only the
//! `ACCOUNT_MAP_OVERRIDE` env applied at startup can move it afterwards.

use anyhow::{Context, Result};
use sqlx::PgPool;

#[derive(Debug, Clone, PartialEq)]
pub struct Person {
    pub id: i64,
    pub slug: String,
    pub display_name: String,
}

#[derive(Debug, PartialEq)]
pub enum BindOutcome {
    Bound(Person),
    /// The account was already bound (to this or another person); unchanged.
    AlreadyBound(Person),
    UnknownPerson,
}

/// The person a LINE account is bound to, if any.
pub async fn person_for(pool: &PgPool, line_user_id: &str) -> Result<Option<Person>> {
    Ok(sqlx::query_as!(
        Person,
        "SELECT p.id, p.slug, p.display_name
         FROM line_accounts la JOIN persons p ON p.id = la.person_id
         WHERE la.line_user_id = $1",
        line_user_id
    )
    .fetch_optional(pool)
    .await?)
}

/// All persons in rota order.
pub async fn persons(pool: &PgPool) -> Result<Vec<Person>> {
    Ok(sqlx::query_as!(
        Person,
        "SELECT id, slug, display_name FROM persons ORDER BY rota_order"
    )
    .fetch_all(pool)
    .await?)
}

/// All person slugs in rota order (what `我是 <slug>` accepts).
pub async fn slugs(pool: &PgPool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar!("SELECT slug FROM persons ORDER BY rota_order")
            .fetch_all(pool)
            .await?,
    )
}

/// Binds an unbound account to `slug`. The first account bound to a person
/// becomes the one mentioned in pushes.
pub async fn bind(pool: &PgPool, line_user_id: &str, slug: &str) -> Result<BindOutcome> {
    let mut tx = pool.begin().await?;
    let Some(person) = sqlx::query_as!(
        Person,
        "SELECT id, slug, display_name FROM persons WHERE slug = $1",
        slug
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(BindOutcome::UnknownPerson);
    };

    // Only claims rows that are new or still unbound; a bound row is left as is.
    let claimed = sqlx::query!(
        "INSERT INTO line_accounts (line_user_id, person_id, bound_at) VALUES ($1, $2, now())
         ON CONFLICT (line_user_id) DO UPDATE
             SET person_id = EXCLUDED.person_id, bound_at = EXCLUDED.bound_at
             WHERE line_accounts.person_id IS NULL",
        line_user_id,
        person.id
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if claimed == 0 {
        tx.rollback().await?;
        let current = person_for(pool, line_user_id)
            .await?
            .context("account row exists but is not bound")?;
        return Ok(BindOutcome::AlreadyBound(current));
    }

    sqlx::query!(
        "UPDATE persons SET primary_line_user_id = COALESCE(primary_line_user_id, $1) WHERE id = $2",
        line_user_id,
        person.id
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(BindOutcome::Bound(person))
}

/// For an unbound account: `true` exactly once, the first time it is asked,
/// so the "please bind" hint is sent once per account.
pub async fn take_bind_prompt(pool: &PgPool, line_user_id: &str) -> Result<bool> {
    let row = sqlx::query!(
        "INSERT INTO line_accounts (line_user_id, bind_prompted_at) VALUES ($1, now())
         ON CONFLICT (line_user_id) DO UPDATE SET bind_prompted_at = now()
             WHERE line_accounts.person_id IS NULL AND line_accounts.bind_prompted_at IS NULL",
        line_user_id
    )
    .execute(pool)
    .await?;
    Ok(row.rows_affected() == 1)
}

/// Applies `ACCOUNT_MAP_OVERRIDE` (line_user_id → slug), the only way to
/// rebind an account. Idempotent; runs at every startup. Fails on an unknown
/// slug so a typo stops the deploy instead of silently being ignored.
pub async fn apply_overrides(pool: &PgPool, overrides: &[(String, String)]) -> Result<()> {
    if overrides.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for (line_user_id, slug) in overrides {
        let person_id = sqlx::query_scalar!("SELECT id FROM persons WHERE slug = $1", slug)
            .fetch_optional(&mut *tx)
            .await?
            .with_context(|| format!("ACCOUNT_MAP_OVERRIDE: unknown person {slug:?}"))?;
        sqlx::query!(
            "INSERT INTO line_accounts (line_user_id, person_id, bound_at) VALUES ($1, $2, now())
             ON CONFLICT (line_user_id) DO UPDATE
                 SET person_id = EXCLUDED.person_id,
                     bound_at = CASE WHEN line_accounts.person_id IS DISTINCT FROM EXCLUDED.person_id
                                     THEN EXCLUDED.bound_at ELSE line_accounts.bound_at END",
            line_user_id,
            person_id
        )
        .execute(&mut *tx)
        .await?;
    }
    // An override may have moved a person's primary account away: keep the
    // current primary if it still belongs to them, else take their earliest
    // bound account (or none).
    sqlx::query!(
        "UPDATE persons p SET primary_line_user_id = (
             SELECT la.line_user_id FROM line_accounts la
             WHERE la.person_id = p.id
             ORDER BY (la.line_user_id IS NOT DISTINCT FROM p.primary_line_user_id) DESC,
                      la.bound_at, la.line_user_id
             LIMIT 1)"
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn primary(pool: &PgPool, slug: &str) -> Option<String> {
        sqlx::query_scalar!(
            "SELECT primary_line_user_id FROM persons WHERE slug = $1",
            slug
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn slug(outcome: BindOutcome) -> String {
        match outcome {
            BindOutcome::Bound(p) | BindOutcome::AlreadyBound(p) => p.slug,
            BindOutcome::UnknownPerson => "<unknown>".into(),
        }
    }

    #[sqlx::test]
    async fn four_accounts_map_to_two_persons(pool: PgPool) {
        for (uid, who) in [
            ("Uj1", "jonathan"),
            ("Uj2", "jonathan"),
            ("Uv1", "vicky"),
            ("Uv2", "vicky"),
        ] {
            assert!(matches!(
                bind(&pool, uid, who).await.unwrap(),
                BindOutcome::Bound(_)
            ));
        }
        let j1 = person_for(&pool, "Uj1").await.unwrap().unwrap();
        let j2 = person_for(&pool, "Uj2").await.unwrap().unwrap();
        assert_eq!(j1, j2, "both accounts are the same person");
        assert_eq!(
            person_for(&pool, "Uv2").await.unwrap().unwrap().slug,
            "vicky"
        );
        assert_eq!(person_for(&pool, "Unobody").await.unwrap(), None);
        // First bound account is the one mentioned.
        assert_eq!(primary(&pool, "jonathan").await.as_deref(), Some("Uj1"));
        assert_eq!(primary(&pool, "vicky").await.as_deref(), Some("Uv1"));
    }

    #[sqlx::test]
    async fn bound_account_cannot_rebind_itself(pool: PgPool) {
        bind(&pool, "U1", "jonathan").await.unwrap();
        let again = bind(&pool, "U1", "vicky").await.unwrap();
        assert!(matches!(again, BindOutcome::AlreadyBound(_)));
        assert_eq!(slug(again), "jonathan", "reports the existing binding");
        assert_eq!(
            person_for(&pool, "U1").await.unwrap().unwrap().slug,
            "jonathan"
        );
    }

    #[sqlx::test]
    async fn unknown_slug_is_rejected(pool: PgPool) {
        assert_eq!(
            bind(&pool, "U1", "bob").await.unwrap(),
            BindOutcome::UnknownPerson
        );
        assert_eq!(person_for(&pool, "U1").await.unwrap(), None);
    }

    #[sqlx::test]
    async fn bind_prompt_is_given_once_and_never_to_bound_accounts(pool: PgPool) {
        assert!(take_bind_prompt(&pool, "U1").await.unwrap());
        assert!(!take_bind_prompt(&pool, "U1").await.unwrap());
        // A prompted account can still bind.
        assert!(matches!(
            bind(&pool, "U1", "vicky").await.unwrap(),
            BindOutcome::Bound(_)
        ));

        bind(&pool, "U2", "jonathan").await.unwrap();
        assert!(!take_bind_prompt(&pool, "U2").await.unwrap());
    }

    #[sqlx::test]
    async fn override_rebinds_and_fixes_primary(pool: PgPool) {
        bind(&pool, "Ua", "jonathan").await.unwrap();
        bind(&pool, "Ub", "jonathan").await.unwrap();
        assert_eq!(primary(&pool, "jonathan").await.as_deref(), Some("Ua"));

        // Ua was mis-bound; it actually belongs to Vicky.
        let overrides = vec![("Ua".to_string(), "vicky".to_string())];
        apply_overrides(&pool, &overrides).await.unwrap();
        assert_eq!(
            person_for(&pool, "Ua").await.unwrap().unwrap().slug,
            "vicky"
        );
        assert_eq!(primary(&pool, "jonathan").await.as_deref(), Some("Ub"));
        assert_eq!(primary(&pool, "vicky").await.as_deref(), Some("Ua"));

        // Idempotent across restarts.
        apply_overrides(&pool, &overrides).await.unwrap();
        assert_eq!(primary(&pool, "jonathan").await.as_deref(), Some("Ub"));
    }

    #[sqlx::test]
    async fn override_with_unknown_slug_fails_without_partial_apply(pool: PgPool) {
        let overrides = vec![
            ("Ua".to_string(), "vicky".to_string()),
            ("Ub".to_string(), "bob".to_string()),
        ];
        assert!(apply_overrides(&pool, &overrides).await.is_err());
        assert_eq!(person_for(&pool, "Ua").await.unwrap(), None);
    }
}

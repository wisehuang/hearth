//! Conversation context for the AI, so a follow-up ("hearth 7點" after the
//! bot asked 幾點) or a reply quoting a bot message can be understood.
//!
//! Only messages addressed to the bot and the bot's own messages are stored
//! (never plain chat), for [`RETENTION`]. The context is shared by the whole
//! group, with speaker names, since anyone may continue a conversation.

use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx;
use sqlx::PgPool;

/// Turns this recent are context for the next request...
const WINDOW: SignedDuration = SignedDuration::from_hours(2);
/// ...at most this many of them.
const MAX_TURNS: i64 = 16;
/// Each turn is cut to this many characters (a 「今天」 card can be 1500).
const MAX_TURN_CHARS: usize = 800;
/// How long after the bot's question an answer needs no 「hearth」.
const ANSWER_WINDOW: SignedDuration = SignedDuration::from_mins(3);
/// Older rows are deleted; quoting an older bot message is then just chat.
pub const RETENTION: SignedDuration = SignedDuration::from_hours(24 * 7);

#[derive(Debug, Clone, PartialEq)]
pub enum Turn {
    User { speaker: String, text: String },
    Bot { text: String },
}

/// What the AI sees besides the request itself.
#[derive(Debug, Default, PartialEq)]
pub struct ChatContext {
    /// Recent turns, oldest first.
    pub turns: Vec<Turn>,
    /// Text of the bot message the request replies to, kept apart so the
    /// model knows which message a short answer ("七點") refers to.
    pub quoted: Option<String>,
}

/// A message addressed to the bot, said by `speaker` (display name).
pub async fn record_user(pool: &PgPool, at: Timestamp, speaker: &str, text: &str) -> Result<()> {
    sqlx::query!(
        "INSERT INTO conversation (at, role, speaker, text) VALUES ($1, 'user', $2, $3)",
        at.to_sqlx(),
        speaker,
        text
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// A message the bot sent; `line_message_id` (when LINE returned one) lets a
/// later quote of it be recognized as talking to the bot. `awaiting` is the
/// LINE account whose answer the message asks for (see [`take_awaited`]).
pub async fn record_bot(
    pool: &PgPool,
    at: Timestamp,
    text: &str,
    line_message_id: Option<&str>,
    awaiting: Option<&str>,
) -> Result<()> {
    sqlx::query!(
        "INSERT INTO conversation (at, role, text, line_message_id, awaiting_user_id)
         VALUES ($1, 'assistant', $2, $3, $4)
         ON CONFLICT (line_message_id) DO NOTHING",
        at.to_sqlx(),
        text,
        line_message_id,
        awaiting
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the bot just asked `line_user_id` a question, so that their
/// message at `now` is probably the answer. Call it for each message of
/// theirs: it clears the question, so only the very next message counts and
/// later chat is never mistaken for an answer.
pub async fn take_awaited(pool: &PgPool, line_user_id: &str, now: Timestamp) -> Result<bool> {
    let asked = sqlx::query_scalar!(
        "UPDATE conversation SET awaiting_user_id = NULL WHERE awaiting_user_id = $1 RETURNING at",
        line_user_id
    )
    .fetch_all(pool)
    .await?;
    Ok(asked
        .into_iter()
        .any(|at| at.to_jiff() >= now - ANSWER_WINDOW))
}

/// Whether `line_message_id` is a message the bot sent (within retention).
pub async fn is_bot_message(pool: &PgPool, line_message_id: &str) -> Result<bool> {
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM conversation WHERE line_message_id = $1) AS "e!""#,
        line_message_id
    )
    .fetch_one(pool)
    .await?)
}

/// Context for a request at `now` that may quote bot message `quoted`.
/// Call it before recording the current request, or the request appears
/// twice.
pub async fn context(pool: &PgPool, now: Timestamp, quoted: Option<&str>) -> Result<ChatContext> {
    let rows = sqlx::query!(
        r#"SELECT id, role, speaker, text FROM conversation
           WHERE at >= $1 ORDER BY at DESC, id DESC LIMIT $2"#,
        (now - WINDOW).to_sqlx(),
        MAX_TURNS
    )
    .fetch_all(pool)
    .await?;
    let turns = rows
        .into_iter()
        .rev()
        .map(|r| turn(&r.role, r.speaker, &r.text))
        .collect();
    let quoted = match quoted {
        Some(id) => sqlx::query_scalar!(
            "SELECT text FROM conversation WHERE line_message_id = $1",
            id
        )
        .fetch_optional(pool)
        .await?
        .map(|t| t.chars().take(MAX_TURN_CHARS).collect()),
        None => None,
    };
    Ok(ChatContext { turns, quoted })
}

fn turn(role: &str, speaker: Option<String>, text: &str) -> Turn {
    let text: String = text.chars().take(MAX_TURN_CHARS).collect();
    match role {
        "user" => Turn::User {
            speaker: speaker.unwrap_or_default(),
            text,
        },
        _ => Turn::Bot { text },
    }
}

/// Deletes turns older than [`RETENTION`].
pub async fn prune(pool: &PgPool, now: Timestamp) -> Result<()> {
    sqlx::query!(
        "DELETE FROM conversation WHERE at < $1",
        (now - RETENTION).to_sqlx()
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[sqlx::test]
    async fn context_is_recent_turns_plus_the_quoted_message(pool: PgPool) {
        let now = ts("2026-12-12T12:00:00Z");
        record_bot(
            &pool,
            ts("2026-12-12T09:00:00Z"),
            "提醒：繳電費",
            Some("m-old"),
            None,
        )
        .await
        .unwrap();
        record_user(
            &pool,
            ts("2026-12-12T11:50:00Z"),
            "Jonathan",
            "晚上提醒我倒垃圾",
        )
        .await
        .unwrap();
        record_bot(
            &pool,
            ts("2026-12-12T11:50:05Z"),
            "要幾點提醒？",
            Some("m1"),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            context(&pool, now, None).await.unwrap().turns,
            [
                Turn::User {
                    speaker: "Jonathan".into(),
                    text: "晚上提醒我倒垃圾".into()
                },
                Turn::Bot {
                    text: "要幾點提醒？".into()
                },
            ],
            "the 09:00 push is outside the window"
        );
        let ctx = context(&pool, now, Some("m-old")).await.unwrap();
        assert_eq!(ctx.turns.len(), 2, "the quoted message is not a turn");
        assert_eq!(ctx.quoted.as_deref(), Some("提醒：繳電費"));
        assert_eq!(
            context(&pool, now, Some("m1"))
                .await
                .unwrap()
                .quoted
                .as_deref(),
            Some("要幾點提醒？"),
            "named even when it is also in the window"
        );
        assert_eq!(
            context(&pool, now, Some("nope")).await.unwrap().quoted,
            None
        );
    }

    #[sqlx::test]
    async fn bot_messages_are_recognized_until_pruned(pool: PgPool) {
        let at = ts("2026-12-01T00:00:00Z");
        record_bot(&pool, at, "x", Some("m1"), None).await.unwrap();
        record_bot(&pool, at, "x", Some("m1"), None).await.unwrap(); // idempotent
        assert!(is_bot_message(&pool, "m1").await.unwrap());
        assert!(!is_bot_message(&pool, "nope").await.unwrap());

        prune(&pool, ts("2026-12-07T23:59:00Z")).await.unwrap();
        assert!(is_bot_message(&pool, "m1").await.unwrap(), "6 days old");
        prune(&pool, ts("2026-12-08T00:01:00Z")).await.unwrap();
        assert!(!is_bot_message(&pool, "m1").await.unwrap());
    }

    #[sqlx::test]
    async fn long_turns_and_many_turns_are_capped(pool: PgPool) {
        let now = ts("2026-12-12T12:00:00Z");
        for i in 0..20 {
            record_user(
                &pool,
                now - SignedDuration::from_secs(60 - i),
                "V",
                &"字".repeat(900),
            )
            .await
            .unwrap();
        }
        let turns = context(&pool, now, None).await.unwrap().turns;
        assert_eq!(turns.len(), 16);
        let Turn::User { text, .. } = &turns[0] else {
            panic!()
        };
        assert_eq!(text.chars().count(), 800);
    }

    #[sqlx::test]
    async fn only_the_asked_persons_next_message_soon_after_is_an_answer(pool: PgPool) {
        let asked = ts("2026-12-12T12:00:00Z");
        let ask = || record_bot(&pool, asked, "幾點？", None, Some("Uj"));
        let soon = asked + SignedDuration::from_mins(2);

        ask().await.unwrap();
        assert!(
            !take_awaited(&pool, "Uv", soon).await.unwrap(),
            "someone else"
        );
        assert!(take_awaited(&pool, "Uj", soon).await.unwrap());
        assert!(!take_awaited(&pool, "Uj", soon).await.unwrap(), "only once");

        ask().await.unwrap();
        let late = asked + SignedDuration::from_mins(4);
        assert!(!take_awaited(&pool, "Uj", late).await.unwrap(), "too late");
        assert!(
            !take_awaited(&pool, "Uj", soon).await.unwrap(),
            "and cleared"
        );
    }
}

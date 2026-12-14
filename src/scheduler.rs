//! In-process scheduler (PLAN §4 排程): a 60-second tick that creates today's
//! chores, queues overdue-chore and recurring reminders, and delivers due pushes.
//!
//! Every push goes through `scheduled_pushes`. Delivery claims a row with a
//! short lease and reuses one LINE retry key per row, so a crash after
//! sending, a duplicate tick, or two overlapping deploys can't double-send.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::domain::chores::{self, local_date};
use crate::domain::quota::{self, Gate};
use crate::domain::{conversation, reminders};
use crate::line::client::Message;

const TICK: Duration = Duration::from_secs(60);
/// A claimed row whose sender died is retried after this.
const LEASE: SignedDuration = SignedDuration::from_mins(5);
/// PLAN §4: remind when a chore is still open this long after its due time.
const REMIND_AFTER: SignedDuration = SignedDuration::from_mins(15);
/// LINE retry keys are valid for 24h; anything older is not sent (and a
/// reminder that late is noise anyway).
const MAX_AGE: SignedDuration = SignedDuration::from_hours(23);

/// What a queued push says: `text`, addressed to `persons` (ids, in order).
/// Persons are resolved to their LINE account only when sent, so someone who
/// binds after a reminder was set is still mentioned. `{"text": "..."}` (the
/// one-off reminder migration) stays valid; unknown fields are ignored.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Payload {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persons: Vec<i64>,
    /// Overdue-chore reminders: its 完成 button completes this instance,
    /// like the one in 「今天」.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chore_instance: Option<i64>,
}

impl Payload {
    /// What to push for row `push_id`, and the same as plain text with
    /// names (what the conversation context records): a card with the text
    /// and a 完成 button, after a line of @-mentions when someone to notify
    /// has an account (Flex can't mention). One push either way, and LINE
    /// bills per push, not per message in it.
    async fn render(&self, pool: &sqlx::PgPool, push_id: i64) -> Result<(Vec<Message>, String)> {
        let rows = sqlx::query!(
            "SELECT id, display_name, primary_line_user_id FROM persons WHERE id = ANY($1)",
            &self.persons
        )
        .fetch_all(pool)
        .await?;
        // Payload order, not row order; an id that no longer exists is dropped.
        let to: Vec<(Option<&str>, &str)> = self
            .persons
            .iter()
            .filter_map(|id| rows.iter().find(|r| r.id == *id))
            .map(|r| (r.primary_line_user_id.as_deref(), r.display_name.as_str()))
            .collect();
        let plain: String = to
            .iter()
            .map(|(_, name)| format!("@{name} "))
            .chain([self.text.clone()])
            .collect();
        let data = match self.chore_instance {
            Some(i) => format!("a=done&i={i}"),
            None => format!("a=rdone&p={push_id}"),
        };
        let mut messages = Vec::new();
        if to.iter().any(|(uid, _)| uid.is_some()) {
            messages.push(trim_end(Message::addressed(&to, "")));
        }
        let names: Vec<String> = to.iter().map(|(_, name)| format!("@{name}")).collect();
        messages.push(card(&self.text, &names.join(" "), &plain, &data));
        Ok((messages, plain))
    }
}

/// `m` without the trailing space [`Message::addressed`] leaves before an
/// empty text.
fn trim_end(m: Message) -> Message {
    match m {
        Message::TextV2 { text, substitution } => Message::TextV2 {
            text: text.trim_end().to_owned(),
            substitution,
        },
        other => other,
    }
}

/// LINE's limit on a Flex message's altText, in characters.
const ALT_TEXT_MAX: usize = 1500;

/// A reminder as a Flex bubble with a 完成 (postback `data`) button; `to`
/// names who it is for (may be empty), `plain` is the altText.
fn card(text: &str, to: &str, plain: &str, data: &str) -> Message {
    let mut alt: String = plain.chars().take(ALT_TEXT_MAX).collect();
    if alt.chars().count() < plain.chars().count() {
        alt.pop();
        alt.push('…');
    }
    let mut body = vec![
        json!({"type": "text", "text": "⏰ 提醒", "size": "sm", "color": "#888888"}),
        json!({"type": "text", "text": text, "wrap": true, "weight": "bold"}),
    ];
    if !to.is_empty() {
        body.push(
            json!({"type": "text", "text": to, "wrap": true, "size": "sm", "color": "#888888"}),
        );
    }
    Message::Flex {
        alt_text: alt,
        contents: json!({"type": "bubble",
        "body": {"type": "box", "layout": "vertical", "spacing": "sm", "contents": body},
        "footer": {"type": "box", "layout": "vertical", "contents": [
            {"type": "button", "style": "primary", "height": "sm",
             "action": {"type": "postback", "label": "完成", "data": data}}
        ]}}),
    }
}

/// Runs until `shutdown`; a tick in progress is finished first.
pub async fn run(state: Arc<AppState>, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = interval.tick() => {}
        }
        if let Err(err) = tick(&state, Timestamp::now()).await {
            tracing::error!(error = format!("{err:#}"), "scheduler tick failed");
        }
    }
}

pub async fn tick(state: &AppState, now: Timestamp) -> Result<()> {
    let today = local_date(now, &state.tz);
    chores::ensure_day(&state.db, today).await?;
    enqueue_chore_reminders(state, today, now).await?;
    reminders::enqueue_recurring(&state.db, now, &state.tz).await?;
    deliver_due(state, now).await?;
    // Redeliveries arrive within minutes; a week of ids is plenty.
    sqlx::query!(
        "DELETE FROM processed_events WHERE received_at < $1",
        (now - SignedDuration::from_hours(24 * 7)).to_sqlx()
    )
    .execute(&state.db)
    .await?;
    conversation::prune(&state.db, now).await?;
    Ok(())
}

/// Queues one reminder per open chore 15 minutes past due, today only.
/// `reminded_at` marks the chore as queued, so it is reminded at most once.
async fn enqueue_chore_reminders(
    state: &AppState,
    today: jiff::civil::Date,
    now: Timestamp,
) -> Result<()> {
    let open = sqlx::query!(
        "SELECT ci.id, ci.assignee_person_id, c.name, c.due_local_time
           FROM chore_instances ci
           JOIN chores c ON c.id = ci.chore_id
           WHERE ci.date = $1 AND c.remind_if_undone
             AND ci.done_at IS NULL AND ci.reminded_at IS NULL",
        today.to_sqlx()
    )
    .fetch_all(&state.db)
    .await?;

    for row in open {
        let due_time = row.due_local_time.to_jiff();
        let due = today
            .to_datetime(due_time)
            .to_zoned_datetime(state.tz.clone())?
            .timestamp();
        if now < due + REMIND_AFTER {
            continue;
        }
        let payload = Payload {
            text: format!(
                "提醒：{}（{}）還沒完成",
                row.name,
                due_time.strftime("%H:%M")
            ),
            persons: row.assignee_person_id.into_iter().collect(),
            chore_instance: Some(row.id),
        };
        let mut tx = state.db.begin().await?;
        let claimed = sqlx::query!(
            "UPDATE chore_instances SET reminded_at = $2
             WHERE id = $1 AND reminded_at IS NULL AND done_at IS NULL",
            row.id,
            now.to_sqlx()
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if claimed == 1 {
            sqlx::query!(
                "INSERT INTO scheduled_pushes (kind, fire_at, payload) VALUES ('chore_reminder', $1, $2)",
                now.to_sqlx(),
                serde_json::to_value(&payload)?
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

async fn deliver_due(state: &AppState, now: Timestamp) -> Result<()> {
    // Pairing mode: nowhere to push yet; rows wait (or expire).
    let Some(group_id) = &state.allowed_group_id else {
        return Ok(());
    };
    let pool = &state.db;

    sqlx::query!(
        "UPDATE scheduled_pushes SET failed_at = $1, last_error = 'expired: too late to send'
         WHERE sent_at IS NULL AND deferred_at IS NULL AND failed_at IS NULL AND fire_at < $2
           AND (claimed_at IS NULL OR claimed_at < $3)",
        now.to_sqlx(),
        (now - MAX_AGE).to_sqlx(),
        (now - LEASE).to_sqlx()
    )
    .execute(pool)
    .await?;

    let claimed = sqlx::query!(
        r#"UPDATE scheduled_pushes
           SET claimed_at = $1, retry_key = COALESCE(retry_key, gen_random_uuid())
           WHERE id IN (
               SELECT id FROM scheduled_pushes
               WHERE sent_at IS NULL AND deferred_at IS NULL AND failed_at IS NULL
                 AND fire_at <= $1 AND (claimed_at IS NULL OR claimed_at < $2)
               ORDER BY fire_at
               LIMIT 10
               FOR UPDATE SKIP LOCKED)
           RETURNING id, kind, payload, retry_key AS "retry_key!""#,
        now.to_sqlx(),
        (now - LEASE).to_sqlx()
    )
    .fetch_all(pool)
    .await?;
    if claimed.is_empty() {
        return Ok(());
    }

    // What one push costs: LINE bills per group member.
    let recipients = state
        .line
        .group_member_count(group_id)
        .await
        .context("group member count")?;

    for row in claimed {
        let payload: Payload = match serde_json::from_value(row.payload) {
            Ok(p) => p,
            Err(err) => {
                mark(
                    pool,
                    row.id,
                    Mark::Failed,
                    &format!("bad payload: {err}"),
                    now,
                )
                .await?;
                continue;
            }
        };
        let used = quota::used_this_month(pool, &state.tz, now).await?;
        let reminders = quota::reminders_this_month(pool, &state.tz, now).await?;
        if let Gate::Defer(reason) = quota::gate(&row.kind, recipients, used, reminders) {
            tracing::warn!(id = row.id, kind = %row.kind, used, reason, "push deferred");
            mark(pool, row.id, Mark::Deferred, reason, now).await?;
            continue;
        }

        let (messages, plain) = payload.render(pool, row.id).await?;
        match state.line.push(group_id, &messages, row.retry_key).await {
            Ok(ids) => {
                if record_sent(pool, row.id, &row.kind, recipients, now).await? {
                    tracing::info!(id = row.id, kind = %row.kind, recipients, "push sent");
                    // Context for the AI, and lets a reply quoting this push
                    // reach the bot. Already sent, so a failure here is only logged.
                    if let Err(err) = conversation::record_bot(
                        pool,
                        now,
                        &plain,
                        // The card: what a reply would quote.
                        ids.last().map(String::as_str),
                        None,
                    )
                    .await
                    {
                        tracing::warn!(error = %err, id = row.id, "recording pushed message failed");
                    }
                }
            }
            // Keep the claim: after the lease the same retry key is reused.
            Err(err) if err.is_retryable() => {
                tracing::warn!(id = row.id, error = %err, "push failed; will retry");
                mark(pool, row.id, Mark::Retry, &err.to_string(), now).await?;
            }
            Err(err) => {
                tracing::error!(id = row.id, error = %err, "push failed permanently");
                mark(pool, row.id, Mark::Failed, &err.to_string(), now).await?;
            }
        }
    }
    Ok(())
}

/// Marks a row sent and logs its cost, unless another worker already did:
/// after a lease takeover both workers see success (the second as a 409),
/// and only the one that flips `sent_at` may count the push.
async fn record_sent(
    pool: &sqlx::PgPool,
    id: i64,
    kind: &str,
    recipients: i64,
    now: Timestamp,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let first = sqlx::query!(
        "UPDATE scheduled_pushes SET sent_at = $2, last_error = NULL WHERE id = $1 AND sent_at IS NULL",
        id,
        now.to_sqlx()
    )
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if first {
        sqlx::query!(
            "INSERT INTO push_log (sent_at, kind, recipients) VALUES ($1, $2, $3)",
            now.to_sqlx(),
            kind,
            recipients as i32
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(first)
}

enum Mark {
    Retry,
    Deferred,
    Failed,
}

async fn mark(pool: &sqlx::PgPool, id: i64, mark: Mark, error: &str, now: Timestamp) -> Result<()> {
    let (deferred, failed) = match mark {
        Mark::Retry => (None, None),
        Mark::Deferred => (Some(now.to_sqlx()), None),
        Mark::Failed => (None, Some(now.to_sqlx())),
    };
    sqlx::query!(
        "UPDATE scheduled_pushes
         SET last_error = $2,
             deferred_at = COALESCE($3, deferred_at),
             failed_at = COALESCE($4, failed_at)
         WHERE id = $1 AND sent_at IS NULL",
        id,
        error,
        deferred as Option<jiff_sqlx::Timestamp>,
        failed as Option<jiff_sqlx::Timestamp>
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::identity;
    use crate::line::client::LineClient;
    use serde_json::json;
    use sqlx::PgPool;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// LINE mock: group of 4 members, push answering `push_status`.
    async fn line(push_status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/bot/group/C1/members/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 4})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/bot/message/push"))
            .respond_with(
                ResponseTemplate::new(push_status)
                    .set_body_json(json!({"sentMessages": [{"id": "pushed"}]})),
            )
            .mount(&server)
            .await;
        server
    }

    fn state(db: PgPool, server: &MockServer, group: Option<&str>) -> AppState {
        AppState {
            channel_secret: "s".into(),
            allowed_group_id: group.map(Into::into),
            db,
            line: LineClient::with_base_url("t".into(), server.uri()),
            ai: None,
            memory: None,
            tz: jiff::tz::TimeZone::get("Asia/Taipei").unwrap(),
            tasks: Default::default(),
        }
    }

    async fn pushes(server: &MockServer) -> Vec<Request> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == "/v2/bot/message/push")
            .collect()
    }

    fn body(r: &Request) -> serde_json::Value {
        serde_json::from_slice(&r.body).unwrap()
    }

    // The vet reminder from the migration: 2026-12-18 18:00 Taipei = 10:00Z.

    #[sqlx::test]
    async fn vet_reminder_is_sent_once_at_its_time(pool: PgPool) {
        let server = line(200).await;
        let s = state(pool.clone(), &server, Some("C1"));

        tick(&s, ts("2026-12-18T09:59:00Z")).await.unwrap();
        assert!(pushes(&server).await.is_empty(), "not before fire time");

        tick(&s, ts("2026-12-18T10:00:30Z")).await.unwrap();
        tick(&s, ts("2026-12-18T10:01:30Z")).await.unwrap();
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 1, "sent exactly once");
        assert_eq!(
            body(&sent[0]),
            json!({"to": "C1", "messages": [card("記得帶維妮去看醫生", "", "記得帶維妮去看醫生", "a=rdone&p=1")]})
        );
        assert_eq!(
            body(&sent[0])["messages"][0]["contents"]["footer"]["contents"][0]["action"],
            json!({"type": "postback", "label": "完成", "data": "a=rdone&p=1"})
        );
        assert!(sent[0].headers.get("x-line-retry-key").is_some());

        assert!(
            conversation::is_bot_message(&pool, "pushed").await.unwrap(),
            "a reply quoting the push reaches the bot"
        );

        let logged = sqlx::query!("SELECT kind, recipients FROM push_log")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(logged.len(), 1);
        assert_eq!(
            (logged[0].kind.as_str(), logged[0].recipients),
            ("reminder", 4)
        );
    }

    #[sqlx::test]
    async fn transient_failure_retries_with_the_same_key_after_the_lease(pool: PgPool) {
        let server = line(500).await;
        let s = state(pool, &server, Some("C1"));
        tick(&s, ts("2026-12-18T10:00:00Z")).await.unwrap();
        tick(&s, ts("2026-12-18T10:02:00Z")).await.unwrap(); // lease still held
        assert_eq!(pushes(&server).await.len(), 1);

        tick(&s, ts("2026-12-18T10:06:00Z")).await.unwrap(); // lease expired
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].headers.get("x-line-retry-key"),
            sent[1].headers.get("x-line-retry-key"),
            "LINE dedupes by this key, so a retry can't double-send"
        );
    }

    #[sqlx::test]
    async fn concurrent_success_is_logged_once(pool: PgPool) {
        // Two workers both got success for the same row (200 and 409).
        let id = sqlx::query_scalar!("SELECT id FROM scheduled_pushes")
            .fetch_one(&pool)
            .await
            .unwrap();
        let now = ts("2026-12-18T10:00:00Z");
        assert!(record_sent(&pool, id, "reminder", 4, now).await.unwrap());
        assert!(!record_sent(&pool, id, "reminder", 4, now).await.unwrap());
        let logged = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!" FROM push_log"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(logged, 1);
    }

    #[sqlx::test]
    async fn permanent_failure_is_not_retried(pool: PgPool) {
        let server = line(400).await;
        let s = state(pool.clone(), &server, Some("C1"));
        tick(&s, ts("2026-12-18T10:00:00Z")).await.unwrap();
        tick(&s, ts("2026-12-18T10:30:00Z")).await.unwrap();
        assert_eq!(pushes(&server).await.len(), 1);
        let failed =
            sqlx::query_scalar!("SELECT failed_at IS NOT NULL AS \"f!\" FROM scheduled_pushes")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(failed);
    }

    #[sqlx::test]
    async fn stale_reminders_expire_instead_of_sending(pool: PgPool) {
        let server = line(200).await;
        let s = state(pool, &server, Some("C1"));
        tick(&s, ts("2026-12-19T12:00:00Z")).await.unwrap(); // 26h late
        assert!(pushes(&server).await.is_empty());
    }

    #[sqlx::test]
    async fn pairing_mode_holds_pushes(pool: PgPool) {
        let server = line(200).await;
        let s = state(pool, &server, None);
        tick(&s, ts("2026-12-18T10:00:00Z")).await.unwrap();
        assert!(pushes(&server).await.is_empty());
    }

    #[sqlx::test]
    async fn quota_guard_defers_reminders(pool: PgPool) {
        sqlx::query!("INSERT INTO push_log (sent_at, kind, recipients) VALUES ('2026-12-10 00:00:00+00', 'reminder', 197)")
            .execute(&pool)
            .await
            .unwrap();
        let server = line(200).await;
        let s = state(pool.clone(), &server, Some("C1"));
        tick(&s, ts("2026-12-18T10:00:00Z")).await.unwrap();
        assert!(pushes(&server).await.is_empty());
        let deferred =
            sqlx::query_scalar!("SELECT deferred_at IS NOT NULL AS \"d!\" FROM scheduled_pushes")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(deferred, "shown in the 「今天」 reply instead");
    }

    #[sqlx::test]
    async fn daily_reminder_fires_once_a_day_until_cancelled(pool: PgPool) {
        // The monthly reminder cap is already reached; daily ones are exempt.
        sqlx::query!(
            "INSERT INTO push_log (sent_at, kind, recipients)
             SELECT '2026-12-01 00:00:00+00', 'reminder', 1 FROM generate_series(1, 30)"
        )
        .execute(&pool)
        .await
        .unwrap();
        let server = line(200).await;
        let s = state(pool.clone(), &server, Some("C1"));
        // Set 12/12 09:00 Taipei for 08:00 daily: first push 12/13 08:00 = 00:00Z.
        let r = reminders::testing::schedule_daily(
            &pool,
            jiff::civil::time(8, 0, 0, 0),
            "吃藥",
            &[],
            false,
            ts("2026-12-12T01:00:00Z"),
            &s.tz,
        )
        .await
        .unwrap();
        assert_eq!(r.fire_at, ts("2026-12-13T00:00:00Z"));

        tick(&s, ts("2026-12-12T23:59:00Z")).await.unwrap();
        assert!(pushes(&server).await.is_empty(), "not before 08:00");
        tick(&s, ts("2026-12-13T00:00:10Z")).await.unwrap();
        tick(&s, ts("2026-12-13T00:00:40Z")).await.unwrap();
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 1, "once on day 1");
        assert_eq!(body(&sent[0])["messages"][0]["altText"], "吃藥");
        assert_eq!(body(&sent[0])["messages"].as_array().unwrap().len(), 1);
        tick(&s, ts("2026-12-14T00:01:00Z")).await.unwrap();
        assert_eq!(pushes(&server).await.len(), 2, "once on day 2");
        let daily_logged = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!" FROM push_log WHERE kind = 'daily_reminder'"#
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(daily_logged, 2);

        // Down from 12/14 until 12/16 09:00: 12/15's is skipped (no catch-up
        // burst), 12/16's goes out an hour late, then back on schedule.
        tick(&s, ts("2026-12-16T01:00:00Z")).await.unwrap();
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 3);
        tick(&s, ts("2026-12-16T01:01:00Z")).await.unwrap();
        tick(&s, ts("2026-12-17T00:00:00Z")).await.unwrap();
        assert_eq!(pushes(&server).await.len(), 4);

        assert!(matches!(
            reminders::cancel(&pool, r.id).await.unwrap(),
            reminders::CancelOutcome::Cancelled(_)
        ));
        tick(&s, ts("2026-12-18T00:00:00Z")).await.unwrap();
        assert_eq!(pushes(&server).await.len(), 4, "stopped");
    }

    #[sqlx::test]
    async fn rotating_reminder_mentions_whose_turn_it_is(pool: PgPool) {
        identity::bind(&pool, "Uv", "vicky").await.unwrap();
        let ids: Vec<i64> = sqlx::query_scalar!("SELECT id FROM persons ORDER BY slug DESC")
            .fetch_all(&pool)
            .await
            .unwrap(); // [vicky, jonathan]
        let server = line(200).await;
        let s = state(pool.clone(), &server, Some("C1"));
        // Set 12/12 09:00 Taipei: Vicky today at 21:00, then Jonathan.
        let set = ts("2026-12-12T01:00:00Z");
        reminders::testing::schedule_daily(
            &pool,
            jiff::civil::time(21, 0, 0, 0),
            "刷牙",
            &ids,
            true,
            set,
            &s.tz,
        )
        .await
        .unwrap();
        // A one-off for Jonathan, who binds only after it was set.
        reminders::testing::schedule(&pool, ts("2026-12-13T13:00:00Z"), "倒垃圾", &ids[1..])
            .await
            .unwrap();

        tick(&s, ts("2026-12-12T13:00:00Z")).await.unwrap();
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        tick(&s, ts("2026-12-13T13:00:00Z")).await.unwrap();
        // The mentions, then the card.
        let sent: Vec<_> = pushes(&server)
            .await
            .iter()
            .map(|r| {
                let m = body(r)["messages"].clone();
                (m[0].clone(), m[1]["altText"].as_str().unwrap().to_owned())
            })
            .collect();
        let mention = |uid: &str| {
            json!({"type": "textV2", "text": "{p0}",
                   "substitution": {"p0": {"type": "mention", "mentionee": {"type": "user", "userId": uid}}}})
        };
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0], (mention("Uv"), "@Vicky 刷牙".to_owned()));
        assert!(
            sent[1..].contains(&(mention("Uj"), "@Jonathan 刷牙".to_owned())),
            "{sent:?}"
        );
        assert!(
            sent[1..].contains(&(mention("Uj"), "@Jonathan 倒垃圾".to_owned())),
            "{sent:?}"
        );

        let recorded = sqlx::query_scalar!(
            "SELECT text FROM conversation WHERE role = 'assistant' ORDER BY id LIMIT 1"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(recorded, "@Vicky 刷牙", "context names who was tagged");
    }

    // 2026-12-12 is Vicky's brushing day; due 21:30 Taipei = 13:30Z.

    #[sqlx::test]
    async fn overdue_brush_mentions_the_assignee_once(pool: PgPool) {
        identity::bind(&pool, "Uv", "vicky").await.unwrap();
        let server = line(200).await;
        let s = state(pool, &server, Some("C1"));

        tick(&s, ts("2026-12-12T13:44:00Z")).await.unwrap();
        assert!(pushes(&server).await.is_empty(), "not before due + 15 min");

        tick(&s, ts("2026-12-12T13:45:00Z")).await.unwrap();
        tick(&s, ts("2026-12-12T13:50:00Z")).await.unwrap();
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 1, "reminded once");
        let messages = &body(&sent[0])["messages"];
        assert_eq!(
            messages[0],
            json!({
                "type": "textV2",
                "text": "{p0}",
                "substitution": {"p0": {"type": "mention", "mentionee": {"type": "user", "userId": "Uv"}}}
            })
        );
        assert_eq!(
            messages[1]["altText"],
            "@Vicky 提醒：維妮刷牙（21:30）還沒完成"
        );
        // Its button completes the chore, like the one in 「今天」.
        let data = messages[1]["contents"]["footer"]["contents"][0]["action"]["data"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(data.starts_with("a=done&i="), "{data}");
        let tapped =
            crate::handlers::commands::postback(&s, Some("Uv"), &data, ts("2026-12-12T13:51:00Z"))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(tapped, "維妮刷牙 已由 Vicky 在 21:51 完成");
    }

    #[sqlx::test]
    async fn a_pushed_reminder_is_done_by_whoever_taps_first(pool: PgPool) {
        use crate::handlers::commands::postback;
        identity::bind(&pool, "Uv", "vicky").await.unwrap();
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        let server = line(200).await;
        let s = state(pool.clone(), &server, Some("C1"));
        let at = ts("2026-12-18T10:05:00Z");
        assert_eq!(
            postback(&s, Some("Uv"), "a=rdone&p=1", at)
                .await
                .unwrap()
                .unwrap(),
            "找不到這個提醒",
            "not sent yet"
        );
        tick(&s, ts("2026-12-18T10:00:30Z")).await.unwrap();
        assert_eq!(
            postback(&s, Some("Uv"), "a=rdone&p=1", at)
                .await
                .unwrap()
                .unwrap(),
            "✅ Vicky 完成了：記得帶維妮去看醫生"
        );
        assert_eq!(
            postback(
                &s,
                Some("Uj"),
                "a=rdone&p=1",
                at + SignedDuration::from_mins(1)
            )
            .await
            .unwrap()
            .unwrap(),
            "記得帶維妮去看醫生 已由 Vicky 在 18:05 完成"
        );
        assert!(
            postback(&s, Some("U9"), "a=rdone&p=1", at)
                .await
                .unwrap()
                .unwrap()
                .contains("我是"),
            "unbound: told to bind"
        );
        assert_eq!(postback(&s, Some("Uv"), "a=rdone", at).await.unwrap(), None);
    }

    #[sqlx::test]
    async fn done_chore_is_not_reminded_and_unbound_assignee_is_named(pool: PgPool) {
        let server = line(200).await;
        let s = state(pool.clone(), &server, Some("C1"));
        // Dec 13 is Jonathan's day; nobody is bound, so his name is used.
        tick(&s, ts("2026-12-13T13:45:00Z")).await.unwrap();
        let sent = pushes(&server).await;
        // Nobody to mention: only the card, which names him.
        let messages = body(&sent[0])["messages"].clone();
        assert_eq!(messages.as_array().unwrap().len(), 1);
        assert_eq!(
            messages[0]["altText"],
            "@Jonathan 提醒：維妮刷牙（21:30）還沒完成"
        );
        assert_eq!(
            messages[0]["contents"]["body"]["contents"][2]["text"],
            "@Jonathan"
        );

        // Dec 14: done before the deadline, no reminder.
        let j = identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        let identity::BindOutcome::Bound(j) = j else {
            panic!()
        };
        chores::complete_by_key(
            &pool,
            jiff::civil::date(2026, 12, 14),
            "brush",
            j.id,
            ts("2026-12-14T13:00:00Z"),
        )
        .await
        .unwrap();
        tick(&s, ts("2026-12-14T14:00:00Z")).await.unwrap();
        assert_eq!(pushes(&server).await.len(), 1);
    }
}

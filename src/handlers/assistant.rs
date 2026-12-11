//! Natural-language requests ("hearth 明天 18:00 提醒我…" or an @-mention of
//! the bot): the AI picks an intent, and this module carries it out with the
//! same domain functions the text commands use, then confirms by reply so a
//! misreading is visible at once (and can be undone with 取消提醒).

use anyhow::Result;
use jiff::Timestamp;

use crate::AppState;
use crate::ai::Intent;
use crate::domain::{identity, memos, reminders};
use crate::handlers::commands::{NO_USER_ID, bind_hint, local_datetime_label};

/// The request text if this message is addressed to the bot: it starts with
/// "hearth" (any case, as a whole word) or @-mentions the bot.
pub fn trigger(text: &str, mentions_bot: bool) -> Option<&str> {
    let t = text.trim();
    let prefix = t.get(..6).filter(|p| p.eq_ignore_ascii_case("hearth"));
    if let Some(p) = prefix {
        let rest = &t[p.len()..];
        // "hearthstone" is not addressed to us.
        // ASCII only: CJK counts as alphanumeric, and "hearth明天…" is for us.
        if !rest.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return Some(
                rest.trim_start_matches(|c: char| c.is_whitespace() || ",，:：".contains(c)),
            );
        }
    }
    mentions_bot.then_some(t)
}

pub async fn respond(
    state: &AppState,
    user_id: Option<&str>,
    request: &str,
    now: Timestamp,
) -> Result<String> {
    let Some(ai) = &state.ai else {
        return Ok("AI 功能尚未設定（缺少 OPENAI_API_KEY）".to_owned());
    };
    let Some(uid) = user_id else {
        return Ok(NO_USER_ID.to_owned());
    };
    let Some(person) = identity::person_for(&state.db, uid).await? else {
        return bind_hint(state).await;
    };
    if request.trim().is_empty() {
        return Ok("想記什麼呢？例：hearth 明天 18:00 提醒我帶維妮看醫生".to_owned());
    }

    let intent = match ai
        .interpret(request, &person.display_name, now, &state.tz)
        .await
    {
        Ok(intent) => intent,
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "AI interpret failed");
            return Ok("AI 暫時無法使用，請稍後再試，或改用指令（說明）".to_owned());
        }
    };

    Ok(match intent {
        Intent::Reminder { at, text } => {
            let fire_at = at.to_zoned_datetime(state.tz.clone())?.timestamp();
            let when = local_datetime_label(fire_at, now, &state.tz);
            if fire_at <= now {
                format!("{when} 已經過了，要改成什麼時候？")
            } else {
                let r = reminders::schedule(&state.db, fire_at, &text).await?;
                format!(
                    "已設定提醒 #{}：{when} {}\n（取消：取消提醒 {}）",
                    r.id, r.text, r.id
                )
            }
        }
        Intent::Memo { text } => match memos::add(&state.db, &text, person.id).await? {
            Some(m) => format!("已記下 #{}：{}", m.id, m.text),
            None => "內容是空的，想記什麼呢？".to_owned(),
        },
        Intent::Clarify { question } => question,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::AiClient;
    use crate::line::client::LineClient;
    use serde_json::{Value, json};
    use sqlx::PgPool;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn trigger_rules() {
        assert_eq!(trigger("hearth 明天提醒我", false), Some("明天提醒我"));
        assert_eq!(trigger("Hearth，記一下", false), Some("記一下"));
        assert_eq!(trigger("HEARTH:買飼料", false), Some("買飼料"));
        assert_eq!(trigger("hearth", false), Some(""));
        assert_eq!(trigger("hearthstone 好玩", false), None);
        assert_eq!(
            trigger("hearth明天提醒我", false),
            Some("明天提醒我"),
            "CJK right after"
        );
        assert_eq!(trigger("明天提醒我", false), None, "plain chat");
        assert_eq!(
            trigger("@hearth 明天提醒我", true),
            Some("@hearth 明天提醒我")
        );
        assert_eq!(trigger("中文開頭", false), None, "non-ASCII start is safe");
    }

    /// OpenAI mock answering every request with `intent`.
    async fn openai(intent: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "completed",
                "output": [{"type": "message", "content": [{"type": "output_text", "text": intent.to_string()}]}]
            })))
            .mount(&server)
            .await;
        server
    }

    fn state(db: PgPool, ai: Option<&MockServer>) -> AppState {
        AppState {
            channel_secret: "s".into(),
            allowed_group_id: Some("C1".into()),
            db,
            line: LineClient::with_base_url("t".into(), "http://127.0.0.1:1".into()),
            ai: ai.map(|s| AiClient::with_base_url("k".into(), "gpt-6-luna".into(), s.uri())),
            tz: jiff::tz::TimeZone::get("Asia/Taipei").unwrap(),
            tasks: Default::default(),
        }
    }

    /// 2026-12-11 (Fri) 10:00 Taipei.
    fn now() -> Timestamp {
        "2026-12-11T02:00:00Z".parse().unwrap()
    }

    #[sqlx::test]
    async fn reminder_is_scheduled_and_confirmed(pool: PgPool) {
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        let ai = openai(json!({"action": "reminder", "remind_at": "2026-12-12T09:00", "text": "繳電費", "question": null})).await;
        let s = state(pool.clone(), Some(&ai));
        let reply = respond(&s, Some("Uj"), "明天早上九點提醒我繳電費", now())
            .await
            .unwrap();
        let r = reminders::upcoming(&pool)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.text == "繳電費")
            .unwrap();
        assert_eq!(
            r.fire_at,
            "2026-12-12T01:00:00Z".parse::<Timestamp>().unwrap(),
            "09:00 Taipei"
        );
        assert_eq!(
            reply,
            format!(
                "已設定提醒 #{0}：12/12（六）09:00 繳電費\n（取消：取消提醒 {0}）",
                r.id
            )
        );
    }

    #[sqlx::test]
    async fn other_year_is_spelled_out(pool: PgPool) {
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        let ai = openai(json!({"action": "reminder", "remind_at": "2027-01-02T09:00", "text": "x", "question": null})).await;
        let s = state(pool, Some(&ai));
        let reply = respond(&s, Some("Uj"), "1/2 九點提醒我", now())
            .await
            .unwrap();
        assert!(reply.contains("：2027/1/2（六）09:00 x"), "{reply}");
    }

    #[sqlx::test]
    async fn past_time_is_questioned_not_scheduled(pool: PgPool) {
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        let ai = openai(json!({"action": "reminder", "remind_at": "2026-12-10T09:00", "text": "x", "question": null})).await;
        let s = state(pool.clone(), Some(&ai));
        let reply = respond(&s, Some("Uj"), "昨天九點提醒我", now())
            .await
            .unwrap();
        assert_eq!(reply, "12/10（四）09:00 已經過了，要改成什麼時候？");
        assert_eq!(
            reminders::upcoming(&pool).await.unwrap().len(),
            1,
            "only the seeded vet reminder"
        );
    }

    #[sqlx::test]
    async fn memo_and_clarify(pool: PgPool) {
        identity::bind(&pool, "Uv", "vicky").await.unwrap();
        let ai = openai(
            json!({"action": "memo", "remind_at": null, "text": "買飼料", "question": null}),
        )
        .await;
        let s = state(pool.clone(), Some(&ai));
        assert!(
            respond(&s, Some("Uv"), "記得買飼料", now())
                .await
                .unwrap()
                .ends_with("：買飼料")
        );

        let ai = openai(
            json!({"action": "clarify", "remind_at": null, "text": "", "question": "要幾點提醒？"}),
        )
        .await;
        let s = state(pool, Some(&ai));
        assert_eq!(
            respond(&s, Some("Uv"), "晚上提醒我", now()).await.unwrap(),
            "要幾點提醒？"
        );
    }

    #[sqlx::test]
    async fn identity_and_configuration_are_checked_first(pool: PgPool) {
        let ai = openai(json!({})).await;
        let s = state(pool.clone(), Some(&ai));
        assert!(
            respond(&s, Some("Unew"), "提醒我", now())
                .await
                .unwrap()
                .contains("請先綁定")
        );
        assert!(
            respond(&s, None, "提醒我", now())
                .await
                .unwrap()
                .contains("沒有提供你的帳號")
        );
        assert!(
            ai.received_requests().await.unwrap().is_empty(),
            "no AI call for unknown speakers"
        );

        let s = state(pool, None);
        assert!(
            respond(&s, Some("Uj"), "提醒我", now())
                .await
                .unwrap()
                .contains("尚未設定")
        );
    }

    #[sqlx::test]
    async fn ai_failure_degrades_to_a_polite_reply(pool: PgPool) {
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        let server = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let s = state(pool, Some(&server));
        assert!(
            respond(&s, Some("Uj"), "提醒我", now())
                .await
                .unwrap()
                .starts_with("AI 暫時無法使用")
        );
    }
}

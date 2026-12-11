//! Messages addressed to the bot ("hearth …" or an @-mention): the AI picks
//! one action and [`commands::run`] carries it out, so the reply confirms
//! what was understood (a misreading is visible at once and can be undone).
//! There are no fixed command words; plain chat never reaches the AI.

use anyhow::Result;
use jiff::Timestamp;

use crate::AppState;
use crate::ai::Action;
use crate::domain::identity;
use crate::handlers::commands;
use crate::line::client::Message;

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

/// The reply to an addressed `request` (the text after the trigger).
pub async fn respond(
    state: &AppState,
    user_id: Option<&str>,
    request: &str,
    now: Timestamp,
) -> Result<Message> {
    if request.trim().is_empty() {
        return Ok(Message::text(commands::HELP));
    }
    let Some(ai) = &state.ai else {
        return Ok(Message::text("AI 功能尚未設定（缺少 OPENAI_API_KEY）"));
    };
    // The model sees who is talking ("我" in 提醒我), not their LINE id.
    let speaker = match user_id {
        Some(uid) => identity::person_for(&state.db, uid)
            .await?
            .map(|p| p.display_name),
        None => None,
    };
    let speaker = speaker.as_deref().unwrap_or("（尚未綁定的成員）");
    let action = match ai.interpret(request, speaker, now, &state.tz).await {
        // Binding is permanent (only ACCOUNT_MAP_OVERRIDE undoes it), so the
        // name must literally be in what was said, not inferred by the model.
        Ok(Action::Bind { slug }) if !request.to_ascii_lowercase().contains(&slug) => {
            Action::Clarify {
                question: format!("要綁定為 {slug} 嗎？請直接說「hearth 我是 {slug}」"),
            }
        }
        Ok(action) => action,
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "AI interpret failed");
            return Ok(Message::text("AI 暫時無法使用，請稍後再試"));
        }
    };
    commands::run(state, user_id, action, now).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::AiClient;
    use crate::domain::reminders;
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

    /// OpenAI mock answering every request with this action JSON.
    async fn openai(action: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "completed",
                "output": [{"type": "message", "content": [{"type": "output_text", "text": action.to_string()}]}]
            })))
            .mount(&server)
            .await;
        server
    }

    fn action(name: &str, text: &str, remind_at: Option<&str>) -> Value {
        json!({"action": name, "remind_at": remind_at, "id": null, "text": text, "question": null})
    }

    fn state(db: PgPool, ai: Option<&MockServer>) -> AppState {
        AppState {
            channel_secret: "s".into(),
            allowed_group_id: Some("C1".into()),
            db,
            line: LineClient::with_base_url("t".into(), "http://127.0.0.1:1".into()),
            ai: ai.map(|s| AiClient::with_base_url("k".into(), "gpt-6-luna".into(), s.uri())),
            memory: None,
            tz: jiff::tz::TimeZone::get("Asia/Taipei").unwrap(),
            tasks: Default::default(),
        }
    }

    /// 2026-12-11 (Fri) 10:00 Taipei.
    fn now() -> Timestamp {
        "2026-12-11T02:00:00Z".parse().unwrap()
    }

    async fn say(s: &AppState, uid: Option<&str>, text: &str) -> String {
        match respond(s, uid, text, now()).await.unwrap() {
            Message::Text { text } => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    async fn ai_requests(server: &MockServer) -> Vec<Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    #[sqlx::test]
    async fn the_ai_decides_and_the_action_runs(pool: PgPool) {
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        let ai = openai(action("reminder", "繳電費", Some("2026-12-12T09:00"))).await;
        let s = state(pool.clone(), Some(&ai));
        let reply = say(&s, Some("Uj"), "明天早上九點提醒我繳電費").await;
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
                "已設定提醒 #{0}：12/12（六）09:00 繳電費\n（取消：hearth 取消提醒 {0}）",
                r.id
            )
        );
        let sent = ai_requests(&ai).await;
        assert_eq!(sent[0]["input"], "Jonathan：明天早上九點提醒我繳電費");
    }

    #[sqlx::test]
    async fn unbound_speakers_reach_the_ai_so_they_can_bind(pool: PgPool) {
        let ai = openai(action("bind", "vicky", None)).await;
        let s = state(pool, Some(&ai));
        assert_eq!(
            say(&s, Some("Unew"), "我是 vicky").await,
            "已綁定：這個帳號是 Vicky"
        );
        assert_eq!(
            ai_requests(&ai).await[0]["input"],
            "（尚未綁定的成員）：我是 vicky"
        );
    }

    #[sqlx::test]
    async fn bind_needs_the_name_in_the_message(pool: PgPool) {
        // The model inferred a person the speaker never named.
        let ai = openai(action("bind", "jonathan", None)).await;
        let s = state(pool.clone(), Some(&ai));
        assert_eq!(
            say(&s, Some("Unew"), "我是他老婆").await,
            "要綁定為 jonathan 嗎？請直接說「hearth 我是 jonathan」"
        );
        assert_eq!(identity::person_for(&pool, "Unew").await.unwrap(), None);
    }

    #[sqlx::test]
    async fn clarify_is_passed_through(pool: PgPool) {
        let ai = openai(json!({"action": "clarify", "remind_at": null, "id": null, "text": "", "question": "要幾點提醒？"})).await;
        let s = state(pool, Some(&ai));
        assert_eq!(say(&s, Some("Uv"), "晚上提醒我").await, "要幾點提醒？");
    }

    #[sqlx::test]
    async fn empty_request_is_help_without_an_ai_call(pool: PgPool) {
        let ai = openai(json!({})).await;
        let s = state(pool, Some(&ai));
        assert_eq!(say(&s, Some("Uj"), "  ").await, commands::HELP);
        assert!(ai_requests(&ai).await.is_empty());
    }

    #[sqlx::test]
    async fn ai_missing_or_failing_degrades_politely(pool: PgPool) {
        let s = state(pool.clone(), None);
        assert!(say(&s, Some("Uj"), "今天").await.contains("尚未設定"));

        let server = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let s = state(pool, Some(&server));
        assert!(
            say(&s, Some("Uj"), "今天")
                .await
                .starts_with("AI 暫時無法使用")
        );
    }
}

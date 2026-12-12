use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hearth::AppState;
use hearth::line::client::LineClient;
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::BodyExt;
use serde_json::json;
use sha2::Sha256;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// Same independently computed vector as the unit test in line::webhook:
// printf '%s' '{"destination":"x","events":[]}' | openssl dgst -sha256 -hmac testsecret -binary | base64
const SECRET: &str = "testsecret";
const EMPTY_BODY: &str = r#"{"destination":"x","events":[]}"#;
const EMPTY_SIG: &str = "F22xU+8jdsLs6heg7RxaQbsNI8aOZvqc6tBlWZ865xE=";

fn state(db: PgPool, allowed_group_id: Option<&str>, line_base_url: &str) -> Arc<AppState> {
    Arc::new(AppState {
        channel_secret: SECRET.into(),
        allowed_group_id: allowed_group_id.map(Into::into),
        db,
        line: LineClient::with_base_url("tok".into(), line_base_url.into()),
        ai: None,
        memory: None,
        tz: jiff::tz::TimeZone::get("Asia/Taipei").unwrap(),
        tasks: Default::default(),
    })
}

/// A pool pointing at a closed port, for requests that must not need the DB.
fn unreachable_db() -> PgPool {
    PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(500))
        .connect_lazy("postgres://postgres@127.0.0.1:1/none")
        .unwrap()
}

fn app_with(db: PgPool) -> Router {
    hearth::app(state(db, Some("C1"), "http://127.0.0.1:1"))
}

fn app() -> Router {
    app_with(unreachable_db())
}

fn sign(body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    STANDARD.encode(mac.finalize().into_bytes())
}

fn callback(body: &str, signature: Option<&str>) -> Request<Body> {
    let mut req = Request::post("/callback").header("content-type", "application/json");
    if let Some(sig) = signature {
        req = req.header("x-line-signature", sig);
    }
    req.body(Body::from(body.to_owned())).unwrap()
}

#[sqlx::test]
async fn healthz_ok_when_db_reachable(pool: PgPool) {
    let res = app_with(pool)
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"ok");
}

#[tokio::test]
async fn healthz_503_when_db_unreachable() {
    let res = app()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn unknown_route_is_404() {
    let res = app()
        .oneshot(Request::get("/nope").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn callback_accepts_signed_empty_batch() {
    // Spec: LINE may POST a body with no events to confirm communication; must 200.
    let res = app()
        .oneshot(callback(EMPTY_BODY, Some(EMPTY_SIG)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn callback_rejects_missing_or_bad_signature() {
    let res = app().oneshot(callback(EMPTY_BODY, None)).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let tampered = EMPTY_BODY.replace('x', "y");
    let res = app()
        .oneshot(callback(&tampered, Some(EMPTY_SIG)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn sign_helper_matches_reference_vector() {
    assert_eq!(sign(EMPTY_BODY), EMPTY_SIG);
}

#[tokio::test]
async fn pairing_mode_replies_with_group_id_on_join() {
    let line = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/bot/message/reply"))
        .and(body_json(json!({
            "replyToken": "rt",
            "messages": [{"type": "text", "text": "請把此 ID 設為 ALLOWED_GROUP_ID：\nCnew"}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sentMessages": []})))
        .expect(1)
        .mount(&line)
        .await;

    // Pairing mode never touches the DB.
    let state = state(unreachable_db(), None, &line.uri());
    let body = json!({"destination": "x", "events": [{
        "type": "join", "webhookEventId": "e1", "replyToken": "rt",
        "source": {"type": "group", "groupId": "Cnew"}
    }]})
    .to_string();
    let res = hearth::app(state.clone())
        .oneshot(callback(&body, Some(&sign(&body))))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Same drain as shutdown: wait for the background dispatch to finish.
    state.tasks.close();
    state.tasks.wait().await;
    // `expect(1)` is verified when `line` drops.
}

/// What an unbound account is told (to bind via the AI).
const BIND_HINT: &str = "請先綁定身分：輸入「hearth 我是 jonathan」或「hearth 我是 vicky」";

#[sqlx::test]
async fn plain_chat_from_unbound_account_gets_one_hint(pool: PgPool) {
    let line = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/bot/message/reply"))
        .and(body_json(json!({
            "replyToken": "rt",
            "messages": [{"type": "text", "text": BIND_HINT}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sentMessages": []})))
        .expect(1)
        .mount(&line)
        .await;

    let state = state(pool, Some("C1"), &line.uri());
    // Not addressed to the bot: no AI involved, just the one-time hint.
    let event = json!({
        "type": "message", "webhookEventId": "e-chat", "replyToken": "rt",
        "source": {"type": "group", "groupId": "C1", "userId": "U1"},
        "message": {"type": "text", "id": "1", "text": "今天"}
    });
    // Delivered twice (LINE redelivery): answered once.
    for _ in 0..2 {
        let body = json!({"destination": "x", "events": [event.clone()]}).to_string();
        let res = hearth::app(state.clone())
            .oneshot(callback(&body, Some(&sign(&body))))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    state.tasks.close();
    state.tasks.wait().await;
}

#[sqlx::test]
async fn hearth_prefix_routes_to_the_ai_layer(pool: PgPool) {
    let line = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/bot/message/reply"))
        .and(body_json(json!({
            "replyToken": "rt",
            "messages": [{"type": "text", "text": "AI 功能尚未設定（缺少 OPENAI_API_KEY）"}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sentMessages": []})))
        .expect(1)
        .mount(&line)
        .await;

    // No AI configured: the AI layer answers that, proving the routing.
    let state = state(pool, Some("C1"), &line.uri());
    let body = json!({"destination": "x", "events": [{
        "type": "message", "webhookEventId": "e-ai", "replyToken": "rt",
        "source": {"type": "group", "groupId": "C1", "userId": "U1"},
        "message": {"type": "text", "id": "1", "text": "hearth 明天九點提醒我繳電費"}
    }]})
    .to_string();
    let res = hearth::app(state.clone())
        .oneshot(callback(&body, Some(&sign(&body))))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    state.tasks.close();
    state.tasks.wait().await;
}

#[sqlx::test]
async fn postback_tap_gets_a_reply(pool: PgPool) {
    let line = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/bot/message/reply"))
        .and(body_json(json!({
            "replyToken": "rt",
            "messages": [{"type": "text", "text": BIND_HINT}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sentMessages": []})))
        .expect(1)
        .mount(&line)
        .await;

    // An unbound account tapping 完成: routed to the postback handler.
    let state = state(pool, Some("C1"), &line.uri());
    let body = json!({"destination": "x", "events": [{
        "type": "postback", "webhookEventId": "e-pb", "replyToken": "rt",
        "source": {"type": "group", "groupId": "C1", "userId": "U1"},
        "postback": {"data": "a=done&i=1"}
    }]})
    .to_string();
    let res = hearth::app(state.clone())
        .oneshot(callback(&body, Some(&sign(&body))))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    state.tasks.close();
    state.tasks.wait().await;
}

#[sqlx::test]
async fn replying_to_a_bot_message_reaches_the_bot(pool: PgPool) {
    hearth::domain::conversation::record_bot(
        &pool,
        jiff::Timestamp::now(),
        "要幾點提醒？",
        Some("bot-1"),
        None,
    )
    .await
    .unwrap();
    let line = MockServer::start().await;
    // No AI configured: the AI layer's answer proves the quote was routed there.
    Mock::given(method("POST"))
        .and(path("/v2/bot/message/reply"))
        .and(body_json(json!({
            "replyToken": "rt",
            "messages": [{"type": "text", "text": "AI 功能尚未設定（缺少 OPENAI_API_KEY）"}]
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"sentMessages": [{"id": "bot-2"}]})),
        )
        .expect(1)
        .mount(&line)
        .await;

    let state = state(pool.clone(), Some("C1"), &line.uri());
    let event = |id: &str, quoted: &str| {
        json!({
            "type": "message", "webhookEventId": id, "replyToken": "rt",
            "source": {"type": "group", "groupId": "C1", "userId": "Uj"},
            "message": {"type": "text", "id": id, "text": "七點", "quotedMessageId": quoted}
        })
    };
    // Quoting the bot: answered. Quoting someone else: chat (Uj was
    // already hinted once, so silent).
    sqlx::query("INSERT INTO line_accounts (line_user_id, bind_prompted_at) VALUES ('Uj', now())")
        .execute(&pool)
        .await
        .unwrap();
    let body =
        json!({"destination": "x", "events": [event("e-q1", "bot-1"), event("e-q2", "someone")]})
            .to_string();
    let res = hearth::app(state.clone())
        .oneshot(callback(&body, Some(&sign(&body))))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    state.tasks.close();
    state.tasks.wait().await;

    // The reply itself is now a bot message too, so it can be quoted next.
    assert!(
        hearth::domain::conversation::is_bot_message(&pool, "bot-2")
            .await
            .unwrap()
    );
}

#[sqlx::test]
async fn an_answer_to_the_bots_question_needs_no_prefix(pool: PgPool) {
    hearth::domain::identity::bind(&pool, "Uj", "jonathan")
        .await
        .unwrap();
    let line = MockServer::start().await;
    Mock::given(path("/v2/bot/message/reply"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sentMessages": []})))
        .expect(2)
        .mount(&line)
        .await;
    let openai = MockServer::start().await;
    let says = |reply: &str, awaiting: bool| {
        let text = json!({"reply": reply, "awaiting_answer": awaiting}).to_string();
        ResponseTemplate::new(200).set_body_json(json!({"status": "completed", "output": [
            {"type": "message", "content": [{"type": "output_text", "text": text}]}
        ]}))
    };
    Mock::given(path("/v1/responses"))
        .respond_with(says("幾點？", true))
        .up_to_n_times(1)
        .mount(&openai)
        .await;
    Mock::given(path("/v1/responses"))
        .respond_with(says("好", false))
        .mount(&openai)
        .await;

    let mut state = state(pool, Some("C1"), &line.uri());
    Arc::get_mut(&mut state).unwrap().ai = Some(hearth::ai::AiClient::with_base_url(
        "k".into(),
        "m".into(),
        openai.uri(),
    ));
    let event = |id: &str, user: &str, text: &str| {
        json!({
            "type": "message", "webhookEventId": id, "replyToken": "rt",
            "source": {"type": "group", "groupId": "C1", "userId": user},
            "message": {"type": "text", "id": id, "text": text}
        })
    };
    // Only Jonathan was asked, and only his next message is the answer.
    sqlx::query("INSERT INTO line_accounts (line_user_id, bind_prompted_at) VALUES ('Uv', now())")
        .execute(&state.db)
        .await
        .unwrap();
    let body = json!({"destination": "x", "events": [
        event("a1", "Uj", "hearth 晚上提醒我倒垃圾"),
        event("a2", "Uv", "我回來了"),
        event("a3", "Uj", "七點"),
        event("a4", "Uj", "晚餐吃什麼"),
    ]})
    .to_string();
    hearth::app(state.clone())
        .oneshot(callback(&body, Some(&sign(&body))))
        .await
        .unwrap();
    state.tasks.close();
    state.tasks.wait().await;

    let asked = openai.received_requests().await.unwrap();
    assert_eq!(asked.len(), 2, "other chat never reaches OpenAI");
    let second: serde_json::Value = serde_json::from_slice(&asked[1].body).unwrap();
    assert_eq!(
        second["input"].as_array().unwrap().last().unwrap()["content"],
        "Jonathan：七點"
    );
}

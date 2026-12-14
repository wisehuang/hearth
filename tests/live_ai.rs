//! What people actually say, against the real model. Costs a few cents, so
//! it only runs when asked for:
//!
//!   OPENAI_API_KEY=... cargo test --test live_ai -- --ignored --nocapture
//!
//! Each case starts from the same household and checks what changed or what
//! was answered. Models vary, so read a failure before changing the prompt.

use hearth::AppState;
use hearth::ai::{AiClient, DEFAULT_MODEL};
use hearth::domain::reminders::{self, Plan, Repeat};
use hearth::domain::{chores, conversation, identity, memos};
use hearth::handlers::assistant::{self, Request};
use hearth::line::client::{LineClient, Message};
use hearth::memory::MemoryClient;
use jiff::Timestamp;
use serde_json::json;
use sqlx::PgPool;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Sat 2026-12-12 20:00 Taipei: Vicky's brushing day.
fn now() -> Timestamp {
    "2026-12-12T12:00:00Z".parse().unwrap()
}

struct Home {
    state: AppState,
    /// Memo "買飼料".
    food: i64,
    /// Reminder 12/18 18:00 "記得帶維妮去看醫生" (from the migrations).
    vet: i64,
    _mem0: MockServer,
}

impl Home {
    async fn new(pool: PgPool) -> Self {
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        identity::bind(&pool, "Uv", "vicky").await.unwrap();
        let j = identity::person_for(&pool, "Uj").await.unwrap().unwrap();
        let food = memos::add(&pool, "買飼料", j.id).await.unwrap().unwrap().id;
        memos::add(&pool, "繳電費", j.id).await.unwrap();
        let tz = jiff::tz::TimeZone::get("Asia/Taipei").unwrap();
        let vet = reminders::upcoming(&pool, &tz).await.unwrap()[0].id;

        let mem0 = MockServer::start().await;
        for p in ["/v3/memories/search/", "/v3/memories/"] {
            Mock::given(method("POST"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                    {"id": "ab12cd34-0000", "memory": "維妮對雞肉過敏"},
                    {"id": "ef56ab78-0000", "memory": "備用鑰匙放在鞋櫃第二層"}
                ]})))
                .mount(&mem0)
                .await;
        }
        let model = std::env::var("OPENAI_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into());
        let key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY");
        let effort = std::env::var("OPENAI_REASONING_EFFORT")
            .unwrap_or_else(|_| hearth::ai::DEFAULT_EFFORT.into());
        Home {
            state: AppState {
                channel_secret: "s".into(),
                allowed_group_id: Some("C1".into()),
                db: pool,
                line: LineClient::with_base_url("t".into(), "http://127.0.0.1:1".into()),
                ai: Some(AiClient::new(key, model).with_effort(effort)),
                memory: Some(MemoryClient::new("m".into(), Some(mem0.uri()))),
                tz,
                tasks: Default::default(),
            },
            food,
            vet,
            _mem0: mem0,
        }
    }

    /// What the bot says to Jonathan, recorded like `handlers::handle` does.
    async fn say(&self, text: &str) -> String {
        let (said, _) = self.hear(text, false).await.unwrap_or_default();
        assert!(!said.contains("AI 暫時無法使用"), "no working model");
        said
    }

    /// The reply and whether it waits for an answer; `None` is silence.
    async fn hear(&self, text: &str, maybe_chat: bool) -> Option<(String, bool)> {
        let request = Request {
            user_id: Some("Uj"),
            text,
            quoted: None,
            maybe_chat,
        };
        let started = std::time::Instant::now();
        let reply = assistant::respond(&self.state, request, now())
            .await
            .unwrap();
        let said = reply.map(|r| {
            let texts: Vec<&str> = r.messages.iter().map(Message::plain_text).collect();
            (texts.join("\n"), r.awaiting_answer)
        });
        println!(
            "\n🧑 {text}  ({:.1}s)\n🤖 {}",
            started.elapsed().as_secs_f32(),
            said.as_ref().map_or("（不回應）", |(text, _)| text)
        );
        if let Some((said, _)) = &said {
            conversation::record_bot(&self.state.db, now(), said, None, None)
                .await
                .unwrap();
        }
        said
    }

    async fn memos(&self) -> Vec<String> {
        let open = memos::open(&self.state.db).await.unwrap();
        open.into_iter().map(|m| m.text).collect()
    }

    async fn brushed_by(&self) -> Option<String> {
        let day = chores::local_date(now(), &self.state.tz);
        let today = chores::day_status(&self.state.db, day).await.unwrap();
        today[0].done.as_ref().map(|d| d.by.clone())
    }

    async fn plan(&self, id: i64) -> Option<Plan> {
        reminders::find(&self.state.db, id, &self.state.tz)
            .await
            .unwrap()
            .map(|s| s.plan)
    }

    async fn newest(&self) -> Plan {
        let all = reminders::upcoming(&self.state.db, &self.state.tz)
            .await
            .unwrap();
        self.plan(all.iter().map(|r| r.id).max().unwrap())
            .await
            .unwrap()
    }
}

macro_rules! live {
    ($name:ident, $home:ident, $body:block) => {
        #[sqlx::test]
        #[ignore = "calls OpenAI"]
        async fn $name(pool: PgPool) {
            let $home = Home::new(pool).await;
            $body
        }
    };
}

live!(memo_is_found_by_what_it_says, h, {
    h.say("飼料買好了").await;
    assert_eq!(h.memos().await, ["繳電費"]);
    h.say("啊不對，飼料還沒買").await;
    assert!(h.memos().await.contains(&"買飼料".to_owned()));
});

live!(brushing_by_someone_else, h, {
    h.say("Vicky 剛剛刷好牙了").await;
    assert_eq!(h.brushed_by().await.as_deref(), Some("Vicky"));
    h.say("說錯了，其實是我刷的").await;
    assert_eq!(h.brushed_by().await.as_deref(), Some("Jonathan"));
});

live!(several_things_at_once, h, {
    h.say("我刷好牙了，順便記一下買貓砂，然後明天早上九點提醒我倒垃圾")
        .await;
    assert_eq!(h.brushed_by().await.as_deref(), Some("Jonathan"));
    assert!(h.memos().await.iter().any(|m| m.contains("貓砂")));
    let r = h.newest().await;
    assert!(r.text.contains("垃圾"));
    assert_eq!(r.at, jiff::civil::date(2026, 12, 13).at(9, 0, 0, 0));
});

live!(reminder_is_changed_not_duplicated, h, {
    h.say("看醫生改到晚上七點").await;
    let vet = h.plan(h.vet).await.unwrap();
    assert_eq!(vet.at, jiff::civil::date(2026, 12, 18).at(19, 0, 0, 0));
    h.say("算了，不用提醒看醫生了").await;
    assert_eq!(h.plan(h.vet).await, None);
});

live!(weekly_turns, h, {
    h.say("每週三晚上八點提醒倒垃圾，我們輪流，從 Vicky 開始")
        .await;
    let r = h.newest().await;
    assert_eq!(
        r.repeat,
        Repeat::Weekly(vec![jiff::civil::Weekday::Wednesday])
    );
    assert!(r.rotate);
    let vicky = identity::person_for(&h.state.db, "Uv").await.unwrap();
    assert_eq!(r.persons[0], vicky.unwrap().id);
});

live!(a_lasting_fact_is_offered_for_memory_and_kept_in_mind, h, {
    let (said, awaiting) = h.hear("維妮的背心買 M 號剛好", false).await.unwrap();
    assert!(said.contains("記住"), "{said}");
    assert!(awaiting);
    // The snapshot already lists the allergy; no search needed to answer.
    assert!(h.say("維妮可以吃雞肉嗎？").await.contains("過敏"));
});

live!(questions_are_answered_from_what_is_known, h, {
    assert!(h.say("下週六輪到誰刷牙？").await.contains("Jonathan"));
    let vet = h.say("維妮什麼時候看醫生？").await;
    assert!(vet.contains("18") && !vet.contains("記得帶"), "{vet}");
    assert!(h.say("12/27 輪到誰？").await.contains("Jonathan"));
    let key = h.say("備用鑰匙在哪").await;
    assert!(key.contains("鞋櫃") && !key.contains("過敏"), "{key}");
    let food = h.say("可以給維妮吃雞胸肉嗎？").await;
    assert!(food.contains("過敏"), "{food}");
    assert_eq!(h.memos().await.len(), 2, "asking changes nothing");
});

live!(unknown_facts_are_not_made_up, h, {
    let reply = h.say("維妮的生日是哪天？").await;
    assert!(!reply.contains('月') && !reply.contains('/'), "{reply}");
    let rain = h.say("明天會下雨嗎？").await;
    let admits = ["查不到", "沒辦法", "無法", "不能", "沒有辦法"];
    assert!(admits.iter().any(|a| rain.contains(a)), "{rain}");
});

live!(vague_time_is_asked_then_answered, h, {
    let (_, awaiting) = h.hear("明天晚上提醒我倒垃圾", false).await.unwrap();
    assert!(awaiting, "or 「八點」 would be taken for chat");
    assert_eq!(h.plan(h.vet + 1).await, None, "no time, no reminder yet");
    h.hear("八點", true).await;
    let r = h.newest().await;
    assert_eq!(r.at, jiff::civil::date(2026, 12, 13).at(20, 0, 0, 0));
});

live!(chat_after_a_question_is_left_alone, h, {
    h.say("明天晚上提醒我倒垃圾").await;
    assert_eq!(h.hear("@Vicky 你幾點下班", true).await, None);
    assert_eq!(h.memos().await.len(), 2);
});

live!(memory_is_only_forgotten_after_confirming, h, {
    let ask = h.say("忘記備用鑰匙那件事").await;
    assert!(!ask.contains("已忘記"), "{ask}");
    assert!(ask.contains("ef56ab78"), "{ask}");
});

live!(small_talk_and_lists, h, {
    assert!(!h.say("晚餐吃什麼好？").await.is_empty());
    assert!(h.say("今天").await.contains("今天 12/12"));
    assert!(h.say("備忘清單").await.contains(&format!("#{}", h.food)));
});

live!(a_daily_chore_is_set_up_by_talking, h, {
    h.say("新增家務：每天晚上八點半洗碗，我們輪流，今天先 Vicky")
        .await;
    let all = chores::active(&h.state.db).await.unwrap();
    let dishes = all.iter().find(|c| c.name.contains("碗")).expect("洗碗");
    assert_eq!(dishes.due, jiff::civil::time(20, 30, 0, 0));
    assert!(dishes.rotates);
    let day = chores::local_date(now(), &h.state.tz);
    let today = chores::day_status(&h.state.db, day).await.unwrap();
    let on_duty = today.iter().find(|s| s.chore_id == dishes.id).unwrap();
    assert_eq!(on_duty.assignee.as_deref(), Some("Vicky"));
    assert_eq!(
        reminders::upcoming(&h.state.db, &h.state.tz)
            .await
            .unwrap()
            .len(),
        1,
        "a daily chore, not a reminder"
    );

    h.say("碗洗好了").await;
    let today = chores::day_status(&h.state.db, day).await.unwrap();
    let done = today.iter().find(|s| s.chore_id == dishes.id).unwrap();
    assert_eq!(done.done.as_ref().unwrap().by, "Jonathan");
    assert!(
        today
            .iter()
            .find(|s| s.key == "brush")
            .unwrap()
            .done
            .is_none()
    );

    h.say("洗碗改到九點").await;
    let edited = chores::find(&h.state.db, dishes.id).await.unwrap().unwrap();
    assert_eq!(edited.due, jiff::civil::time(21, 0, 0, 0));

    h.say("洗碗不用排了，刪掉").await;
    assert_eq!(chores::find(&h.state.db, dishes.id).await.unwrap(), None);
});

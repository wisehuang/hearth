//! Natural-language input parsing via the OpenAI Responses API.
//!
//! Every message addressed to the bot is turned into exactly one [`Action`]
//! here; there are no fixed command words. The model only *interprets*; it
//! never writes anything itself (the handlers execute the action). Strict
//! Structured Outputs guarantee the JSON shape, and the result is validated
//! again here (time format, ids, non-empty text), so anything unclear becomes
//! a clarifying question instead of a guess.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::domain::conversation::{ChatContext, Turn};
use crate::domain::identity::Person;

const API_BASE: &str = "https://api.openai.com";
pub const DEFAULT_MODEL: &str = "gpt-6-luna";

#[derive(Clone)]
pub struct AiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
}

/// What the bot should do with an addressed message.
#[derive(Debug, PartialEq)]
pub enum Action {
    /// Today's chores, held-back reminders and memos.
    Today,
    ListMemos,
    ListReminders,
    ListMemories,
    Quota,
    Help,
    WhoAmI,
    /// The speaker says which person they are (slug, lowercase ASCII).
    Bind {
        slug: String,
    },
    /// A to-do without a time.
    AddMemo {
        text: String,
    },
    CompleteMemo {
        id: i64,
    },
    /// Today's brushing is done.
    Brushed,
    /// Push `text` to the group at local time `at` (business time zone);
    /// if `daily`, every day at `at`'s time of day. `assignees` are person
    /// slugs to @ (lowercase, deduplicated, possibly unknown), in the order
    /// said. With `rotate` (daily only) they take turns per day, the first
    /// today; an incomplete or empty list is filled in by the handler.
    Reminder {
        at: DateTime,
        text: String,
        daily: bool,
        assignees: Vec<String>,
        rotate: bool,
    },
    CancelReminder {
        id: i64,
    },
    /// Store a fact the speaker explicitly asked to be remembered.
    Remember {
        text: String,
    },
    /// A question to answer from remembered facts.
    Answer {
        question: String,
    },
    /// Forget a remembered fact: an id from 記憶清單, or a description.
    Forget {
        target: String,
    },
    /// Not enough information (or not a supported request): ask back.
    Clarify {
        question: String,
    },
}

impl AiClient {
    pub fn new(api_key: String, model: String) -> Self {
        Self::with_base_url(api_key, model, API_BASE.to_owned())
    }

    pub fn with_base_url(api_key: String, model: String, base_url: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client with static config");
        Self {
            http,
            base_url,
            api_key,
            model,
        }
    }

    /// Interprets `text` said by `speaker` (a display name), one of
    /// `members` if bound, with `context` for follow-ups;
    /// a quoted bot message is attached to the request itself. The model is told the full local date (with
    /// year and weekday) and zone of `now`, so it can resolve "明天晚上六點"
    /// without guessing; `Action::Reminder` times are in `tz`.
    pub async fn interpret(
        &self,
        context: &ChatContext,
        text: &str,
        speaker: &str,
        members: &[Person],
        now: Timestamp,
        tz: &TimeZone,
    ) -> Result<Action> {
        let mut input: Vec<Value> = context
            .turns
            .iter()
            .map(|t| match t {
                Turn::User { speaker, text } => {
                    json!({"role": "user", "content": format!("{speaker}：{text}")})
                }
                Turn::Bot { text } => json!({"role": "assistant", "content": text}),
            })
            .collect();
        let request = match &context.quoted {
            Some(q) => format!("{speaker}（回覆 bot 的「{q}」）：{text}"),
            None => format!("{speaker}：{text}"),
        };
        input.push(json!({"role": "user", "content": request}));
        let body = json!({
            "model": self.model,
            "instructions": instructions(members, now, tz),
            "input": input,
            // Family chat: don't keep it on OpenAI's side.
            "store": false,
            "reasoning": {"effort": "low"},
            "text": {"format": {
                "type": "json_schema",
                "name": "hearth_action",
                "strict": true,
                "schema": schema(members),
            }},
        });
        let res = self
            .http
            .post(format!("{}/v1/responses", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .context("OpenAI request failed")?;
        let status = res.status();
        if !status.is_success() {
            let body = res.text().await.unwrap_or_default();
            bail!("OpenAI API {status}: {body}");
        }
        let response: Value = res.json().await.context("OpenAI response is not JSON")?;
        parse_action(&output_text(&response)?)
    }
}

fn instructions(members: &[Person], now: Timestamp, tz: &TimeZone) -> String {
    let members: Vec<String> = members
        .iter()
        .map(|p| format!("{}（{}）", p.slug, p.display_name))
        .collect();
    let members = members.join("、");
    let z = now.to_zoned_datetime(tz.clone());
    // %A is the English weekday name; the model handles it fine and it keeps
    // the date unambiguous next to the ISO date.
    let now_local = z.strftime("%Y-%m-%d %A %H:%M");
    let zone = tz.iana_name().unwrap_or("local time");
    format!(
        "你是家用 LINE bot「hearth」的輸入解析器：判斷使用者**最後一則訊息**要做哪一個動作。\n\
         前面的訊息是群組裡最近和 bot 的對話（user 訊息開頭是說話者名字，assistant 是 bot 的回覆），只用來補足最後一則缺少的資訊（時間、內容、指的是哪一筆、「第二個」對應的編號），不要重做對話中已完成的動作。最後一則若標示「回覆 bot 的「…」」，就是在接那則訊息，優先依它補資訊。\n\
         現在時間（{zone}）：{now_local}。\n\
         成員（代號（名字））：{members}。\n\
         動作（action）與欄位：\n\
         - today：看今天的輪值、提醒、備忘（例：今天、今天要做什麼）\n\
         - brushed：今天的維妮刷牙做完了（例：刷了、刷好牙了）\n\
         - memo：記一筆沒有時間的待辦事項。text 是內容（例：記一下買飼料）\n\
         - list_memos：列出待辦備忘\n\
         - complete_memo：完成某筆備忘。id 是備忘編號（例：完成 3、#3 做完了）\n\
         - reminder：在指定時間推播提醒到群組。remind_at 用當地時間 YYYY-MM-DDTHH:MM；text 是要提醒的事，簡短、保留原意。「每天」重複的提醒 daily 填 true，remind_at 填下一次的時間（例：每天早上 8 點提醒吃藥）；其他重複方式（每週、平日、每月…）還不支援，用 clarify 說明只能設單次或每天。\
           assignees 是要 @ 的成員代號，照說的順序；「我」是說話者；「我們、大家、兩個人」填所有成員；沒說要提醒誰（例：提醒倒垃圾）填 []。\
           說「輪流」時 rotate 填 true，assignees 第一位是今天輪到的人（例：輪流，今天我），沒說從誰開始就填 []；只有每天的提醒能輪流，單次提醒說輪流就 clarify\n\
         - list_reminders：列出還沒送出的提醒（含每天的提醒）\n\
         - cancel_reminder：取消提醒（每天的提醒取消後就不再提醒）。id 是提醒編號\n\
         - remember：說話者**明確要求記住**的事實（例：記住維妮對雞肉過敏）。text 寫成完整一句\n\
         - answer：詢問以前記住的事（例：維妮對什麼過敏？）。text 是問題\n\
         - list_memories：列出記住的事（例：你記得什麼）\n\
         - forget：刪除一件記住的事。text 是代號（例：ab12cd34）或那件事的描述\n\
         - quota：本月推播用量\n\
         - bind：說話者明確表明自己是誰（例：我是 vicky）。text 是名字（英文小寫）\n\
         - whoami：問自己綁定的是誰\n\
         - help：問能做什麼、怎麼用，或只打招呼\n\
         - clarify：資訊不足、時間不明確（例如只說「晚上」沒說幾點）、時間已過去、要完成或取消卻沒給編號、分不清是待辦還是要記住的事，或不屬於以上任何動作。question 用繁體中文簡短回問或說明能做什麼\n\
         規則：時間和編號必須來自最後一則訊息或前面對話中明確出現的內容，不要猜；「早上/下午/晚上」沒有明確幾點就 clarify。「我是說…」不是 bind。沒用到的欄位填 null（text 填空字串，daily、rotate 填 false，assignees 填 []）。"
    )
}

fn schema(members: &[Person]) -> Value {
    let slugs: Vec<&str> = members.iter().map(|p| p.slug.as_str()).collect();
    let mut slug = json!({"type": "string"});
    if !slugs.is_empty() {
        slug["enum"] = json!(slugs);
    }
    json!({
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": [
                "today", "brushed", "memo", "list_memos", "complete_memo",
                "reminder", "list_reminders", "cancel_reminder",
                "remember", "answer", "list_memories", "forget",
                "quota", "bind", "whoami", "help", "clarify"
            ]},
            "remind_at": {
                "type": ["string", "null"],
                "description": "Local time YYYY-MM-DDTHH:MM, only for reminder"
            },
            "daily": {
                "type": "boolean",
                "description": "Repeat every day at remind_at's time; only for reminder"
            },
            "assignees": {
                "type": "array",
                "items": slug,
                "description": "Member slugs to mention, only for reminder; [] when unused"
            },
            "rotate": {
                "type": "boolean",
                "description": "Assignees take turns, one per day; only for daily reminders"
            },
            "id": {
                "type": ["integer", "null"],
                "description": "Memo or reminder number, only for complete_memo / cancel_reminder"
            },
            "text": {"type": "string", "description": "Content, fact, question, forget target or name; empty when unused"},
            "question": {"type": ["string", "null"], "description": "Only for clarify"}
        },
        "required": ["action", "remind_at", "daily", "assignees", "rotate", "id", "text", "question"],
        "additionalProperties": false
    })
}

/// The assistant message text from a Responses API result. Reasoning items
/// may precede it; a refusal or an incomplete response is an error.
fn output_text(response: &Value) -> Result<String> {
    if response["status"] != "completed" {
        bail!(
            "OpenAI response not completed: {}",
            response["incomplete_details"]
        );
    }
    let content = response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().into_iter().flatten());
    for part in content {
        match part["type"].as_str() {
            Some("output_text") => {
                return part["text"]
                    .as_str()
                    .map(str::to_owned)
                    .context("output_text without text");
            }
            Some("refusal") => bail!("model refused: {}", part["refusal"]),
            _ => {}
        }
    }
    bail!("no output_text in OpenAI response")
}

/// Validates the model's JSON into an [`Action`]. Bad or missing fields turn
/// into a clarifying question rather than an error the user can't act on.
fn parse_action(json_text: &str) -> Result<Action> {
    #[derive(Deserialize)]
    struct Raw {
        action: String,
        remind_at: Option<String>,
        // Defaulted so a reply from before the field existed still parses.
        #[serde(default)]
        daily: bool,
        #[serde(default)]
        assignees: Vec<String>,
        #[serde(default)]
        rotate: bool,
        id: Option<i64>,
        text: String,
        question: Option<String>,
    }
    let raw: Raw = serde_json::from_str(json_text).context("action JSON does not match schema")?;
    let text = raw.text.trim().to_owned();
    let id = raw.id.filter(|&id| id > 0);
    let unclear = || {
        Action::Clarify {
        question: "我不太確定你要我做什麼，可以說清楚一點嗎？（例：hearth 今天、hearth 12/18 18:00 提醒帶維妮看醫生）".into(),
    }
    };
    let has_text = !text.is_empty();
    Ok(match raw.action.as_str() {
        "today" => Action::Today,
        "brushed" => Action::Brushed,
        "list_memos" => Action::ListMemos,
        "list_reminders" => Action::ListReminders,
        "list_memories" => Action::ListMemories,
        "quota" => Action::Quota,
        "whoami" => Action::WhoAmI,
        "help" => Action::Help,
        "memo" if has_text => Action::AddMemo { text },
        "remember" if has_text => Action::Remember { text },
        "answer" if has_text => Action::Answer { question: text },
        "forget" if has_text => Action::Forget { target: text },
        "complete_memo" => id.map_or_else(unclear, |id| Action::CompleteMemo { id }),
        "cancel_reminder" => id.map_or_else(unclear, |id| Action::CancelReminder { id }),
        // Slugs are ASCII (persons.slug); anything else is not a name we know.
        "bind" if has_text && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
            Action::Bind {
                slug: text.to_ascii_lowercase(),
            }
        }
        "reminder" => match raw
            .remind_at
            .as_deref()
            .map(|s| DateTime::strptime("%Y-%m-%dT%H:%M", s))
        {
            Some(Ok(_)) if raw.rotate && !raw.daily => Action::Clarify {
                question: "只有每天的提醒能輪流，單次提醒要 @ 誰呢？".into(),
            },
            Some(Ok(at)) if has_text => {
                let mut assignees: Vec<String> = Vec::new();
                for a in raw.assignees {
                    let a = a.trim().to_ascii_lowercase();
                    if !a.is_empty() && !assignees.contains(&a) {
                        assignees.push(a);
                    }
                }
                Action::Reminder {
                    at,
                    text,
                    daily: raw.daily,
                    assignees,
                    rotate: raw.rotate,
                }
            }
            _ => unclear(),
        },
        "clarify" => match raw.question.map(|q| q.trim().to_owned()) {
            Some(q) if !q.is_empty() => Action::Clarify { question: q },
            _ => unclear(),
        },
        _ => unclear(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn completed(action: Value) -> Value {
        json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "id": "rs_1", "summary": []},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": action.to_string(), "annotations": []}
                ]}
            ]
        })
    }

    #[tokio::test]
    async fn sends_strict_schema_without_storing_and_parses_reminder() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(header("authorization", "Bearer sk-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(completed(raw(
                "reminder",
                "帶維妮看醫生",
                None,
                Some("2026-12-18T18:00"),
            ))))
            .expect(1)
            .mount(&server)
            .await;
        let ai = AiClient::with_base_url("sk-test".into(), DEFAULT_MODEL.into(), server.uri());
        let context = ChatContext {
            turns: vec![
                Turn::User {
                    speaker: "Vicky".into(),
                    text: "今天".into(),
                },
                Turn::Bot {
                    text: "今天 12/11（五）".into(),
                },
            ],
            quoted: Some("要提醒什麼？".into()),
        };
        let action = ai
            .interpret(
                &context,
                "12/18 晚上六點提醒我帶維妮看醫生",
                "Jonathan",
                &[
                    Person {
                        id: 1,
                        slug: "jonathan".into(),
                        display_name: "Jonathan".into(),
                    },
                    Person {
                        id: 2,
                        slug: "vicky".into(),
                        display_name: "Vicky".into(),
                    },
                ],
                "2026-12-11T02:00:00Z".parse().unwrap(),
                &TimeZone::get("Asia/Taipei").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            action,
            Action::Reminder {
                at: date(2026, 12, 18).at(18, 0, 0, 0),
                text: "帶維妮看醫生".into(),
                daily: false,
                assignees: vec![],
                rotate: false,
            }
        );

        let req: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(req["model"], "gpt-6-luna");
        assert_eq!(req["store"], false);
        assert_eq!(
            req["input"],
            json!([
                {"role": "user", "content": "Vicky：今天"},
                {"role": "assistant", "content": "今天 12/11（五）"},
                {"role": "user", "content": "Jonathan（回覆 bot 的「要提醒什麼？」）：12/18 晚上六點提醒我帶維妮看醫生"}
            ]),
            "history first, the request last"
        );
        assert_eq!(req["text"]["format"]["strict"], true);
        assert_eq!(req["text"]["format"]["type"], "json_schema");
        let instructions = req["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("現在時間（Asia/Taipei）：2026-12-11 Friday 10:00"),
            "year, weekday and zone must reach the model: {instructions}"
        );
        assert!(instructions.contains("jonathan（Jonathan）、vicky（Vicky）"));
        let schema = &req["text"]["format"]["schema"];
        assert_eq!(
            schema["properties"]["assignees"]["items"]["enum"],
            json!(["jonathan", "vicky"])
        );
        assert_eq!(
            schema["required"].as_array().unwrap().len(),
            schema["properties"].as_object().unwrap().len(),
            "strict mode needs every property required"
        );
    }

    /// Model output with every schema field; unused ones null/empty.
    fn raw(action: &str, text: &str, id: Option<i64>, remind_at: Option<&str>) -> Value {
        json!({"action": action, "remind_at": remind_at, "id": id, "text": text, "question": null})
    }

    #[test]
    fn parse_action_maps_every_action() {
        let p = |v: Value| parse_action(&v.to_string()).unwrap();
        assert_eq!(p(raw("today", "", None, None)), Action::Today);
        assert_eq!(p(raw("brushed", "", None, None)), Action::Brushed);
        assert_eq!(p(raw("list_memos", "", None, None)), Action::ListMemos);
        assert_eq!(
            p(raw("list_reminders", "", None, None)),
            Action::ListReminders
        );
        assert_eq!(
            p(raw("list_memories", "", None, None)),
            Action::ListMemories
        );
        assert_eq!(p(raw("quota", "", None, None)), Action::Quota);
        assert_eq!(p(raw("whoami", "", None, None)), Action::WhoAmI);
        assert_eq!(p(raw("help", "", None, None)), Action::Help);
        assert_eq!(
            p(raw("memo", " 買飼料 ", None, None)),
            Action::AddMemo {
                text: "買飼料".into()
            }
        );
        assert_eq!(
            p(raw("complete_memo", "", Some(3), None)),
            Action::CompleteMemo { id: 3 }
        );
        assert_eq!(
            p(
                json!({"action": "reminder", "remind_at": "2026-12-12T08:00", "daily": true,
                     "assignees": ["Vicky", "jonathan", "vicky"], "rotate": true,
                     "id": null, "text": "吃藥", "question": null})
            ),
            Action::Reminder {
                at: date(2026, 12, 12).at(8, 0, 0, 0),
                text: "吃藥".into(),
                daily: true,
                assignees: vec!["vicky".into(), "jonathan".into()],
                rotate: true,
            }
        );
        assert!(
            matches!(
                p(
                    json!({"action": "reminder", "remind_at": "2026-12-12T08:00", "daily": false,
                         "assignees": [], "rotate": true, "id": null, "text": "吃藥", "question": null})
                ),
                Action::Clarify { .. }
            ),
            "a one-off can't rotate"
        );
        assert_eq!(
            p(raw("cancel_reminder", "", Some(5), None)),
            Action::CancelReminder { id: 5 }
        );
        assert_eq!(
            p(raw("bind", "Vicky", None, None)),
            Action::Bind {
                slug: "vicky".into()
            }
        );
        assert_eq!(
            p(raw("remember", "維妮對雞肉過敏", None, None)),
            Action::Remember {
                text: "維妮對雞肉過敏".into()
            }
        );
        assert_eq!(
            p(raw("answer", "維妮對什麼過敏？", None, None)),
            Action::Answer {
                question: "維妮對什麼過敏？".into()
            }
        );
        assert_eq!(
            p(raw("forget", "ab12cd34", None, None)),
            Action::Forget {
                target: "ab12cd34".into()
            }
        );
        assert_eq!(
            p(
                json!({"action": "clarify", "remind_at": null, "id": null, "text": "", "question": "幾點？"})
            ),
            Action::Clarify {
                question: "幾點？".into()
            }
        );
    }

    #[test]
    fn parse_action_asks_instead_of_guessing() {
        let p = |v: Value| parse_action(&v.to_string()).unwrap();
        for bad in [
            raw("reminder", "x", None, Some("明天晚上")),
            raw("reminder", "x", None, None),
            raw("reminder", " ", None, Some("2026-12-18T18:00")),
            raw("memo", "", None, None),
            raw("remember", " ", None, None),
            raw("answer", "", None, None),
            raw("forget", "", None, None),
            raw("complete_memo", "", None, None),
            raw("cancel_reminder", "", Some(0), None),
            raw("bind", "維琪", None, None),
            raw("bind", "", None, None),
            raw("nonsense", "", None, None),
        ] {
            assert!(matches!(p(bad.clone()), Action::Clarify { .. }), "{bad}");
        }
    }

    #[test]
    fn refusal_and_incomplete_are_errors() {
        let refusal = json!({"status": "completed", "output": [
            {"type": "message", "content": [{"type": "refusal", "refusal": "no"}]}
        ]});
        assert!(output_text(&refusal).is_err());
        let incomplete = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": []});
        assert!(output_text(&incomplete).is_err());
    }
}

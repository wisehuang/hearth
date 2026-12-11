//! Natural-language input parsing via the OpenAI Responses API.
//!
//! The model only *interprets* a message into one structured intent; it never
//! writes anything itself. Strict Structured Outputs guarantee the JSON shape,
//! and the result is validated again here (time format, non-empty text), so
//! anything unclear becomes a clarifying question instead of a guess.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde::Deserialize;
use serde_json::{Value, json};

const API_BASE: &str = "https://api.openai.com";
pub const DEFAULT_MODEL: &str = "gpt-6-luna";

#[derive(Clone)]
pub struct AiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
}

#[derive(Debug, PartialEq)]
pub enum Intent {
    /// Push `text` to the group at local time `at` (business time zone).
    Reminder {
        at: DateTime,
        text: String,
    },
    Memo {
        text: String,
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

    /// Interprets `text` said by `speaker`. The model is told the full local
    /// date (with year and weekday) and zone of `now`, so it can resolve
    /// "明天晚上六點" without guessing; `Intent::Reminder` times are in `tz`.
    pub async fn interpret(
        &self,
        text: &str,
        speaker: &str,
        now: Timestamp,
        tz: &TimeZone,
    ) -> Result<Intent> {
        let body = json!({
            "model": self.model,
            "instructions": instructions(now, tz),
            "input": format!("{speaker}：{text}"),
            // Family chat: don't keep it on OpenAI's side.
            "store": false,
            "reasoning": {"effort": "low"},
            "text": {"format": {
                "type": "json_schema",
                "name": "hearth_intent",
                "strict": true,
                "schema": schema(),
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
        parse_intent(&output_text(&response)?)
    }
}

fn instructions(now: Timestamp, tz: &TimeZone) -> String {
    let z = now.to_zoned_datetime(tz.clone());
    // %A is the English weekday name; the model handles it fine and it keeps
    // the date unambiguous next to the ISO date.
    let now_local = z.strftime("%Y-%m-%d %A %H:%M");
    let zone = tz.iana_name().unwrap_or("local time");
    format!(
        "你是家用 LINE bot「hearth」的輸入解析器，只負責把一句話轉成一個動作。\n\
         現在時間（{zone}）：{now_local}。\n\
         動作：\n\
         - reminder：在指定時間推播提醒到家庭群組。remind_at 用當地時間 YYYY-MM-DDTHH:MM；text 是要提醒的事，簡短、保留原意。\n\
         - memo：記一筆沒有時間的待辦備忘。text 是備忘內容。\n\
         - clarify：資訊不足、時間不明確（例如只說「晚上」沒說幾點）、時間已過去，或不是提醒/備忘的請求時使用；question 用繁體中文簡短回問或說明能做什麼。\n\
         規則：不要猜測時間；「早上/下午/晚上」沒有明確幾點就 clarify。沒用到的欄位填 null（text 填空字串）。"
    )
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": ["reminder", "memo", "clarify"]},
            "remind_at": {
                "type": ["string", "null"],
                "description": "Local time YYYY-MM-DDTHH:MM, only for reminder"
            },
            "text": {"type": "string", "description": "Reminder or memo content; empty for clarify"},
            "question": {"type": ["string", "null"], "description": "Only for clarify"}
        },
        "required": ["action", "remind_at", "text", "question"],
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

/// Validates the model's JSON into an [`Intent`]. Bad or missing fields turn
/// into a clarifying question rather than an error the user can't act on.
fn parse_intent(json_text: &str) -> Result<Intent> {
    #[derive(Deserialize)]
    struct Raw {
        action: String,
        remind_at: Option<String>,
        text: String,
        question: Option<String>,
    }
    let raw: Raw = serde_json::from_str(json_text).context("intent JSON does not match schema")?;
    let text = raw.text.trim().to_owned();
    let unclear = || {
        Intent::Clarify {
        question: "我不太確定要記什麼或什麼時間，可以說清楚一點嗎？（例：hearth 12/18 18:00 提醒帶維妮看醫生）".into(),
    }
    };
    Ok(match raw.action.as_str() {
        "reminder" => match raw
            .remind_at
            .as_deref()
            .map(|s| DateTime::strptime("%Y-%m-%dT%H:%M", s))
        {
            Some(Ok(at)) if !text.is_empty() => Intent::Reminder { at, text },
            _ => unclear(),
        },
        "memo" if !text.is_empty() => Intent::Memo { text },
        "clarify" => match raw.question.map(|q| q.trim().to_owned()) {
            Some(q) if !q.is_empty() => Intent::Clarify { question: q },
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

    fn completed(intent: Value) -> Value {
        json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "id": "rs_1", "summary": []},
                {"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": intent.to_string(), "annotations": []}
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
            .respond_with(ResponseTemplate::new(200).set_body_json(completed(json!({
                "action": "reminder", "remind_at": "2026-12-18T18:00",
                "text": "帶維妮看醫生", "question": null
            }))))
            .expect(1)
            .mount(&server)
            .await;
        let ai = AiClient::with_base_url("sk-test".into(), DEFAULT_MODEL.into(), server.uri());
        let intent = ai
            .interpret(
                "12/18 晚上六點提醒我帶維妮看醫生",
                "Jonathan",
                "2026-12-11T02:00:00Z".parse().unwrap(),
                &TimeZone::get("Asia/Taipei").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            intent,
            Intent::Reminder {
                at: date(2026, 12, 18).at(18, 0, 0, 0),
                text: "帶維妮看醫生".into()
            }
        );

        let req: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(req["model"], "gpt-6-luna");
        assert_eq!(req["store"], false);
        assert_eq!(req["input"], "Jonathan：12/18 晚上六點提醒我帶維妮看醫生");
        assert_eq!(req["text"]["format"]["strict"], true);
        assert_eq!(req["text"]["format"]["type"], "json_schema");
        let instructions = req["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("現在時間（Asia/Taipei）：2026-12-11 Friday 10:00"),
            "year, weekday and zone must reach the model: {instructions}"
        );
    }

    #[test]
    fn parse_intent_validates_fields() {
        let p = |v: Value| parse_intent(&v.to_string()).unwrap();
        assert_eq!(
            p(json!({"action": "memo", "remind_at": null, "text": " 買飼料 ", "question": null})),
            Intent::Memo {
                text: "買飼料".into()
            }
        );
        assert_eq!(
            p(json!({"action": "clarify", "remind_at": null, "text": "", "question": "幾點？"})),
            Intent::Clarify {
                question: "幾點？".into()
            }
        );
        // Malformed time, missing time, blank text: ask instead of guessing.
        for bad in [
            json!({"action": "reminder", "remind_at": "明天晚上", "text": "x", "question": null}),
            json!({"action": "reminder", "remind_at": null, "text": "x", "question": null}),
            json!({"action": "reminder", "remind_at": "2026-12-18T18:00", "text": " ", "question": null}),
            json!({"action": "memo", "remind_at": null, "text": "", "question": null}),
        ] {
            assert!(matches!(p(bad.clone()), Intent::Clarify { .. }), "{bad}");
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

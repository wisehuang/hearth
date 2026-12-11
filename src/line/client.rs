//! Outbound Messaging API calls: reply (free), push (counts against the
//! monthly quota), and the quota usage query.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

const API_BASE: &str = "https://api.line.me";

#[derive(Clone)]
pub struct LineClient {
    http: reqwest::Client,
    base_url: String,
    access_token: String,
}

/// Message objects we send.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Message {
    Text {
        text: String,
    },
    /// `contents` is a Flex container (bubble) built with `json!`; `alt_text`
    /// (max 1500 chars) is what notifications and the chat list show.
    Flex {
        #[serde(rename = "altText")]
        alt_text: String,
        contents: serde_json::Value,
    },
    /// Text with `{key}` placeholders substituted by mentions (group chats
    /// only). Literal braces must be doubled; see [`Message::addressed`].
    TextV2 {
        text: String,
        substitution: serde_json::Value,
    },
}

impl Message {
    pub fn text(text: impl Into<String>) -> Self {
        Message::Text { text: text.into() }
    }

    /// What the message says, as plain text (a Flex message's altText).
    pub fn plain_text(&self) -> &str {
        match self {
            Message::Text { text } | Message::TextV2 { text, .. } => text,
            Message::Flex { alt_text, .. } => alt_text,
        }
    }

    /// `text` addressed to people, in order. Each is `(LINE user id, name)`:
    /// with an account it becomes a mention that notifies them, without one
    /// (not bound yet) just their name. No one addressed: plain text.
    pub fn addressed(to: &[(Option<&str>, &str)], text: &str) -> Self {
        if to.iter().all(|(uid, _)| uid.is_none()) {
            let mut out: String = to.iter().map(|(_, name)| format!("{name} ")).collect();
            out.push_str(text);
            return Message::text(out);
        }
        // textV2 placeholders are `{key}`; literal braces must be doubled.
        let escape = |s: &str| s.replace('{', "{{").replace('}', "}}");
        let mut out = String::new();
        let mut substitution = serde_json::Map::new();
        for (i, (uid, name)) in to.iter().enumerate() {
            match uid {
                Some(uid) => {
                    out.push_str(&format!("{{p{i}}} "));
                    substitution.insert(
                        format!("p{i}"),
                        json!({"type": "mention", "mentionee": {"type": "user", "userId": uid}}),
                    );
                }
                None => out.push_str(&format!("{} ", escape(name))),
            }
        }
        out.push_str(&escape(text));
        Message::TextV2 {
            text: out,
            substitution: substitution.into(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LineError {
    #[error("LINE API {status}: {body}")]
    Status {
        status: reqwest::StatusCode,
        body: String,
    },
    #[error("LINE API request failed: {0}")]
    Transport(#[from] reqwest::Error),
}

impl LineError {
    /// Per "Retry failed API requests": retry on 5xx and timeouts/network
    /// errors; never on other 4xx (429 needs a human look at the cause).
    pub fn is_retryable(&self) -> bool {
        match self {
            LineError::Status { status, .. } => status.is_server_error(),
            // Malformed request/response won't fix itself on retry.
            LineError::Transport(e) => !(e.is_builder() || e.is_decode()),
        }
    }
}

impl LineClient {
    pub fn new(access_token: String) -> Self {
        Self::with_base_url(access_token, API_BASE.to_owned())
    }

    /// Points the client at another host; used by tests with a mock server.
    pub fn with_base_url(access_token: String, base_url: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client with static config");
        Self {
            http,
            base_url,
            access_token,
        }
    }

    /// Reply with a webhook's reply token. Free, single-use, and only valid
    /// shortly after the event, so callers should reply promptly. Returns
    /// the sent message ids (see [`sent_ids`]).
    pub async fn reply(
        &self,
        reply_token: &str,
        messages: &[Message],
    ) -> Result<Vec<String>, LineError> {
        let body = json!({ "replyToken": reply_token, "messages": messages });
        let res = self
            .send(self.post("/v2/bot/message/reply").json(&body))
            .await?;
        Ok(sent_ids(res).await)
    }

    /// Push to a user/group. Consumes quota (per recipient in a group).
    ///
    /// `retry_key` makes retries safe: LINE executes a request with a given
    /// key at most once (keys live 24h). Reuse the same key, recipient and
    /// messages when retrying. A 409 means an earlier attempt with this key
    /// was already accepted, so it is reported as success (with no ids).
    pub async fn push(
        &self,
        to: &str,
        messages: &[Message],
        retry_key: Uuid,
    ) -> Result<Vec<String>, LineError> {
        let body = json!({ "to": to, "messages": messages });
        let req = self
            .post("/v2/bot/message/push")
            .header("X-Line-Retry-Key", retry_key.to_string())
            .json(&body);
        match self.send(req).await {
            Ok(res) => Ok(sent_ids(res).await),
            Err(LineError::Status { status, .. }) if status == reqwest::StatusCode::CONFLICT => {
                tracing::info!(%retry_key, "push already accepted earlier (409)");
                Ok(Vec::new())
            }
            Err(e) => Err(e),
        }
    }

    /// Messages sent this month per LINE. Approximate by LINE's own docs, so
    /// it complements (does not replace) our `push_log` count.
    pub async fn quota_consumption(&self) -> Result<u64, LineError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Usage {
            total_usage: u64,
        }
        let res = self
            .send(
                self.http
                    .get(format!(
                        "{}/v2/bot/message/quota/consumption",
                        self.base_url
                    ))
                    .bearer_auth(&self.access_token),
            )
            .await?;
        Ok(res.json::<Usage>().await?.total_usage)
    }

    /// Users in the group, excluding the bot: what one push to it costs.
    pub async fn group_member_count(&self, group_id: &str) -> Result<i64, LineError> {
        #[derive(Deserialize)]
        struct Count {
            count: i64,
        }
        let res = self
            .send(
                self.http
                    .get(format!(
                        "{}/v2/bot/group/{group_id}/members/count",
                        self.base_url
                    ))
                    .bearer_auth(&self.access_token),
            )
            .await?;
        Ok(res.json::<Count>().await?.count)
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(&self.access_token)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, LineError> {
        let res = req.send().await?;
        let status = res.status();
        if status.is_success() {
            return Ok(res);
        }
        // Error bodies are small JSON ({"message": ..., "details": [...]}).
        let body = res.text().await.unwrap_or_default();
        Err(LineError::Status { status, body })
    }
}

/// Ids from a successful send's `sentMessages`. Best-effort: the message
/// already went out, so an unreadable body yields no ids, never an error.
/// The reference types `id` as a number but its example shows a string, so
/// both are accepted.
async fn sent_ids(res: reqwest::Response) -> Vec<String> {
    let body: serde_json::Value = res.json().await.unwrap_or_default();
    body["sentMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| match &m["id"] {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client() -> (MockServer, LineClient) {
        let server = MockServer::start().await;
        let client = LineClient::with_base_url("tok".into(), server.uri());
        (server, client)
    }

    #[tokio::test]
    async fn reply_sends_token_and_messages() {
        let (server, client) = client().await;
        Mock::given(method("POST"))
            .and(path("/v2/bot/message/reply"))
            .and(header("authorization", "Bearer tok"))
            .and(body_json(json!({
                "replyToken": "rt",
                "messages": [{"type": "text", "text": "hi"}]
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"sentMessages": [
                    {"id": "461230966842064897", "quoteToken": "q"}
                ]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            client.reply("rt", &[Message::text("hi")]).await.unwrap(),
            ["461230966842064897"]
        );
    }

    #[tokio::test]
    async fn sent_ids_accept_numbers_and_tolerate_odd_bodies() {
        let (server, client) = client().await;
        Mock::given(path("/v2/bot/message/reply"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"sentMessages": [{"id": 42}]})),
            )
            .mount(&server)
            .await;
        Mock::given(path("/v2/bot/message/push"))
            .respond_with(ResponseTemplate::new(200)) // no body at all
            .mount(&server)
            .await;
        assert_eq!(client.reply("rt", &[]).await.unwrap(), ["42"]);
        assert!(
            client
                .push("C1", &[], Uuid::new_v4())
                .await
                .unwrap()
                .is_empty(),
            "a send that succeeded stays a success"
        );
    }

    #[tokio::test]
    async fn push_sends_retry_key_and_treats_409_as_done() {
        let (server, client) = client().await;
        let key = Uuid::new_v4();
        Mock::given(method("POST"))
            .and(path("/v2/bot/message/push"))
            .and(header("x-line-retry-key", key.to_string().as_str()))
            .and(body_json(json!({
                "to": "C1",
                "messages": [{"type": "text", "text": "hi"}]
            })))
            .respond_with(ResponseTemplate::new(409).set_body_json(json!({"message": "dup"})))
            .expect(1)
            .mount(&server)
            .await;
        client
            .push("C1", &[Message::text("hi")], key)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn errors_carry_status_and_retryability() {
        let (server, client) = client().await;
        Mock::given(path("/v2/bot/message/push"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(path("/v2/bot/message/reply"))
            .respond_with(
                ResponseTemplate::new(400).set_body_string(r#"{"message":"Invalid reply token"}"#),
            )
            .mount(&server)
            .await;

        let err = client
            .push("C1", &[Message::text("x")], Uuid::new_v4())
            .await
            .unwrap_err();
        assert!(err.is_retryable(), "5xx is retryable");

        let err = client
            .reply("bad", &[Message::text("x")])
            .await
            .unwrap_err();
        assert!(!err.is_retryable(), "4xx is not");
        assert!(err.to_string().contains("Invalid reply token"));
    }

    #[test]
    fn addressed_mentions_bound_names_unbound_and_escapes_braces() {
        let m = Message::addressed(&[(Some("U1"), "Jonathan"), (None, "Vicky{")], "提醒 {x}");
        assert_eq!(
            serde_json::to_value(m).unwrap(),
            json!({
                "type": "textV2",
                "text": "{p0} Vicky{{ 提醒 {{x}}",
                "substitution": {"p0": {"type": "mention", "mentionee": {"type": "user", "userId": "U1"}}}
            })
        );
        assert_eq!(
            Message::addressed(&[(None, "Vicky")], "提醒 {x}"),
            Message::text("Vicky 提醒 {x}")
        );
        assert_eq!(Message::addressed(&[], "提醒"), Message::text("提醒"));
    }

    #[test]
    fn flex_message_uses_alt_text_key() {
        let m = Message::Flex {
            alt_text: "今天".into(),
            contents: json!({"type": "bubble"}),
        };
        assert_eq!(
            serde_json::to_value(m).unwrap(),
            json!({"type": "flex", "altText": "今天", "contents": {"type": "bubble"}})
        );
    }

    #[tokio::test]
    async fn reads_quota_consumption() {
        let (server, client) = client().await;
        Mock::given(method("GET"))
            .and(path("/v2/bot/message/quota/consumption"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalUsage": 42})))
            .mount(&server)
            .await;
        assert_eq!(client.quota_consumption().await.unwrap(), 42);
    }
}

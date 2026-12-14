//! OpenAI Responses API client: one model turn at a time.
//!
//! A turn ends in tool calls or in an [`Answer`]. Nothing is kept on
//! OpenAI's side (`store: false`), so the caller sends the whole exchange
//! each time, including the model's own (encrypted) reasoning items.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

const API_BASE: &str = "https://api.openai.com";
pub const DEFAULT_MODEL: &str = "gpt-6-luna";
/// More thought than `low` for matching 「飼料買好了」 to the right memo or
/// working out 「下下週三」, still well inside the 45-second budget.
pub const DEFAULT_EFFORT: &str = "medium";
/// Accepted `OPENAI_REASONING_EFFORT` values; a typo fails at startup
/// instead of on every request.
pub const EFFORTS: [&str; 6] = ["none", "minimal", "low", "medium", "high", "xhigh"];

#[derive(Clone)]
pub struct AiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    effort: String,
}

/// What the model produced in one turn.
#[derive(Debug)]
pub struct Step {
    /// Every output item as received, to append to the next turn's input.
    pub items: Vec<Value>,
    pub outcome: Outcome,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Calls(Vec<Call>),
    Answer(Answer),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub call_id: String,
    pub name: String,
    /// JSON text, as the model wrote it.
    pub arguments: String,
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct Answer {
    /// `None` when there is nothing to add to what the tools already showed.
    pub reply: Option<String>,
    /// The reply asks the speaker something.
    pub awaiting_answer: bool,
}

impl AiClient {
    pub fn new(api_key: String, model: String) -> Self {
        Self::with_base_url(api_key, model, API_BASE.to_owned())
    }

    pub fn with_base_url(api_key: String, model: String, base_url: String) -> Self {
        let http = reqwest::Client::builder()
            // The caller's 45-second budget for all turns is what counts;
            // this only stops a hung connection outliving it.
            .timeout(Duration::from_secs(45))
            .build()
            .expect("reqwest client with static config");
        Self {
            http,
            base_url,
            api_key,
            model,
            effort: DEFAULT_EFFORT.to_owned(),
        }
    }

    /// Reasoning effort, one of [`EFFORTS`].
    pub fn with_effort(mut self, effort: String) -> Self {
        self.effort = effort;
        self
    }

    /// One turn over `input`. With `may_call` false the model has to answer.
    pub async fn step(
        &self,
        instructions: &str,
        input: &[Value],
        tools: &Value,
        may_call: bool,
    ) -> Result<Step> {
        let body = json!({
            "model": self.model,
            "instructions": instructions,
            "input": input,
            "tools": tools,
            "tool_choice": if may_call { "auto" } else { "none" },
            // Family chat: don't keep it on OpenAI's side.
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "reasoning": {"effort": self.effort},
            "text": {"format": {
                "type": "json_schema",
                "name": "answer",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": {
                        "reply": {"type": ["string", "null"],
                                  "description": "給使用者看的話；工具顯示的內容已經足夠時填 null"},
                        "awaiting_answer": {"type": "boolean",
                                            "description": "reply 是在問說話者問題、等他回答時填 true"}
                    },
                    "required": ["reply", "awaiting_answer"],
                    "additionalProperties": false
                }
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
        parse(response)
    }
}

/// A refusal or an incomplete response is an error.
fn parse(mut response: Value) -> Result<Step> {
    if response["status"] != "completed" {
        bail!(
            "OpenAI response not completed: {}",
            response["incomplete_details"]
        );
    }
    let Value::Array(items) = response["output"].take() else {
        bail!("OpenAI response without output");
    };
    let mut calls = Vec::new();
    let mut answer = None;
    for item in &items {
        match item["type"].as_str() {
            Some("function_call") => {
                let field = |key: &str| {
                    item[key]
                        .as_str()
                        .map(str::to_owned)
                        .with_context(|| format!("function_call without {key}"))
                };
                calls.push(Call {
                    call_id: field("call_id")?,
                    name: field("name")?,
                    arguments: field("arguments")?,
                });
            }
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    match part["type"].as_str() {
                        Some("output_text") => answer = part["text"].as_str(),
                        Some("refusal") => bail!("model refused: {}", part["refusal"]),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    // Text next to calls was written before their results: not the answer.
    let outcome = if calls.is_empty() {
        let text = answer.context("no output_text in OpenAI response")?;
        Outcome::Answer(serde_json::from_str(text).context("answer does not match schema")?)
    } else {
        Outcome::Calls(calls)
    };
    Ok(Step { items, outcome })
}

/// Scripted OpenAI responses for tests.
#[cfg(test)]
pub mod testing {
    use super::*;
    use std::sync::Mutex;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    pub fn call(name: &str, args: Value) -> Value {
        json!({"type": "function_call", "id": "fc", "call_id": format!("call-{name}"),
               "name": name, "arguments": args.to_string()})
    }

    pub fn answer(reply: Option<&str>, awaiting_answer: bool) -> Value {
        let text = json!({"reply": reply, "awaiting_answer": awaiting_answer}).to_string();
        json!({"type": "message", "role": "assistant",
               "content": [{"type": "output_text", "text": text, "annotations": []}]})
    }

    /// Answers each request with the next turn (a list of output items),
    /// then fails with 500 once they run out.
    pub async fn model(turns: Vec<Vec<Value>>) -> MockServer {
        let server = MockServer::start().await;
        let turns = Mutex::new(turns.into_iter());
        Mock::given(path("/v1/responses"))
            .respond_with(move |_: &Request| match turns.lock().unwrap().next() {
                Some(output) => ResponseTemplate::new(200)
                    .set_body_json(json!({"status": "completed", "output": output})),
                None => ResponseTemplate::new(500),
            })
            .mount(&server)
            .await;
        server
    }

    pub async fn requests(server: &MockServer) -> Vec<Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{answer, call, model, requests};
    use super::*;

    #[tokio::test]
    async fn sends_everything_unstored_and_reads_calls_and_answers() {
        let server = model(vec![
            vec![
                json!({"type": "reasoning", "id": "rs", "encrypted_content": "x", "summary": []}),
                call("show_memos", json!({})),
            ],
            vec![answer(Some("好"), true)],
        ])
        .await;
        let ai = AiClient::with_base_url("sk".into(), DEFAULT_MODEL.into(), server.uri());
        let input = [json!({"role": "user", "content": "嗨"})];
        let step = ai.step("規則", &input, &json!([]), true).await.unwrap();
        assert_eq!(step.items.len(), 2, "reasoning is kept for the next turn");
        assert!(matches!(step.outcome, Outcome::Calls(c) if c[0].name == "show_memos"));
        let step = ai.step("規則", &input, &json!([]), false).await.unwrap();
        assert_eq!(
            step.outcome,
            Outcome::Answer(Answer {
                reply: Some("好".into()),
                awaiting_answer: true
            })
        );
        let sent = requests(&server).await;
        assert_eq!(sent[0]["store"], false);
        assert_eq!(sent[0]["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(sent[0]["text"]["format"]["strict"], true);
        assert_eq!(sent[0]["tool_choice"], "auto");
        assert_eq!(sent[0]["reasoning"]["effort"], DEFAULT_EFFORT);
        assert_eq!(sent[1]["tool_choice"], "none");
        assert!(ai.step("", &input, &json!([]), true).await.is_err(), "500");
    }

    #[test]
    fn refusal_and_incomplete_are_errors() {
        assert!(
            parse(json!({"status": "completed", "output": [
                {"type": "message", "content": [{"type": "refusal", "refusal": "no"}]}
            ]}))
            .is_err()
        );
        assert!(
            parse(json!({"status": "incomplete",
                         "incomplete_details": {"reason": "max_output_tokens"}, "output": []}))
            .is_err()
        );
        assert!(parse(json!({"status": "completed", "output": []})).is_err());
    }
}

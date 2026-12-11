//! Long-term memory via the Mem0 Platform API (PLAN §9, as narrowed on
//! 2026-12-11): only facts someone explicitly asks the bot to remember are
//! stored. Ordinary chat is never sent here.
//!
//! Everything lives in one household scope (`USER_ID`), stored verbatim
//! (`infer: false`, so Mem0 runs no extraction LLM over it). Every read and
//! delete is filtered by that scope, so a typed id can't reach another
//! project's memories.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

const API_BASE: &str = "https://api.mem0.ai";
/// The single Mem0 entity all hearth memories belong to.
const USER_ID: &str = "hearth-household";
/// Listing is for humans in a chat; one page is plenty. Forgetting by id
/// only sees this page too (a known limit, far above household use).
const LIST_PAGE_SIZE: usize = 50;
/// Id characters shown to users (記憶清單) and the fewest accepted back.
pub const SHORT_ID_LEN: usize = 8;

#[derive(Clone)]
pub struct MemoryClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Memory {
    pub id: String,
    pub memory: String,
}

impl Memory {
    /// The id prefix users see and type back.
    pub fn short_id(&self) -> &str {
        self.id.get(..SHORT_ID_LEN).unwrap_or(&self.id)
    }
}

/// First page of memories plus how many exist in total.
#[derive(Debug, PartialEq)]
pub struct Listing {
    pub memories: Vec<Memory>,
    pub total: usize,
}

/// Outcome of forgetting by id prefix.
#[derive(Debug, PartialEq)]
pub enum ForgetOutcome {
    Forgotten(Memory),
    NotFound,
    /// Several memories start with the prefix; nothing was deleted.
    Ambiguous(Vec<Memory>),
}

#[derive(Deserialize)]
struct Results {
    results: Vec<Memory>,
    /// Present on list responses.
    #[serde(default)]
    count: Option<usize>,
}

/// `target` as an id prefix if it looks like one: at least [`SHORT_ID_LEN`]
/// hex digits (UUID dashes allowed), optionally wrapped in the `[...]` that
/// 記憶清單 shows. Anything else is a description, not an id.
pub fn as_id_prefix(target: &str) -> Option<String> {
    let t = target
        .trim()
        .trim_start_matches(['[', '#'])
        .trim_end_matches(']');
    let hex = t.chars().filter(char::is_ascii_hexdigit).count();
    (hex >= SHORT_ID_LEN && t.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .then(|| t.to_ascii_lowercase())
}

impl MemoryClient {
    pub fn new(api_key: String, base_url: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            // A reply token is waiting on this call.
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client with static config");
        let base_url = base_url.unwrap_or_else(|| API_BASE.to_owned());
        Self {
            http,
            // "https://api.mem0.ai/" would otherwise produce "//v3/...".
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
        }
    }

    /// Stores `text` verbatim, attributed to person `by` (slug). Mem0
    /// processes adds asynchronously; a 2xx means accepted.
    pub async fn add(&self, text: &str, by: &str) -> Result<()> {
        self.post(
            "/v3/memories/add/",
            json!({
                "messages": [{"role": "user", "content": text}],
                "user_id": USER_ID,
                "metadata": {"by": by},
                "infer": false,
            }),
        )
        .await
        .map(drop)
    }

    /// The memories most relevant to `query`, best first.
    pub async fn search(&self, query: &str, top_k: u32) -> Result<Vec<Memory>> {
        let res = self
            .post(
                "/v3/memories/search/",
                json!({"query": query, "filters": {"user_id": USER_ID}, "top_k": top_k}),
            )
            .await?;
        Ok(res
            .json::<Results>()
            .await
            .context("Mem0 search response")?
            .results)
    }

    /// The first page of stored memories.
    pub async fn list(&self) -> Result<Listing> {
        let res = self
            .post(
                &format!("/v3/memories/?page=1&page_size={LIST_PAGE_SIZE}"),
                json!({"filters": {"user_id": USER_ID}}),
            )
            .await?;
        let page = res.json::<Results>().await.context("Mem0 list response")?;
        Ok(Listing {
            total: page.count.unwrap_or(page.results.len()),
            memories: page.results,
        })
    }

    /// Deletes the one memory (in our scope) whose id starts with `prefix`
    /// (see [`as_id_prefix`]). Ids are looked up in our own listing, never
    /// passed through as typed.
    pub async fn forget(&self, prefix: &str) -> Result<ForgetOutcome> {
        let prefix = prefix.to_ascii_lowercase();
        let mut matches: Vec<Memory> = self
            .list()
            .await?
            .memories
            .into_iter()
            .filter(|m| m.id.to_ascii_lowercase().starts_with(&prefix))
            .collect();
        let m = match matches.len() {
            0 => return Ok(ForgetOutcome::NotFound),
            1 => matches.remove(0),
            _ => return Ok(ForgetOutcome::Ambiguous(matches)),
        };
        let res = self
            .http
            .delete(format!("{}/v1/memories/{}/", self.base_url, m.id))
            .header("Authorization", format!("Token {}", self.api_key))
            .send()
            .await
            .context("Mem0 request failed")?;
        check(res).await?;
        Ok(ForgetOutcome::Forgotten(m))
    }

    async fn post(&self, path: &str, body: Value) -> Result<reqwest::Response> {
        let res = self
            .http
            .post(format!("{}{path}", self.base_url))
            .header("Authorization", format!("Token {}", self.api_key))
            .json(&body)
            .send()
            .await
            .context("Mem0 request failed")?;
        check(res).await
    }
}

async fn check(res: reqwest::Response) -> Result<reqwest::Response> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    let body = res.text().await.unwrap_or_default();
    bail!("Mem0 API {status}: {body}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client() -> (MockServer, MemoryClient) {
        let server = MockServer::start().await;
        let client = MemoryClient::new("m0-key".into(), Some(server.uri()));
        (server, client)
    }

    #[tokio::test]
    async fn add_stores_verbatim_in_the_household_scope() {
        let (server, client) = client().await;
        Mock::given(method("POST"))
            .and(path("/v3/memories/add/"))
            .and(header("authorization", "Token m0-key"))
            .and(body_json(json!({
                "messages": [{"role": "user", "content": "維妮對雞肉過敏"}],
                "user_id": "hearth-household",
                "metadata": {"by": "vicky"},
                "infer": false
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"event_id": "e1", "status": "PENDING"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        client.add("維妮對雞肉過敏", "vicky").await.unwrap();
    }

    #[tokio::test]
    async fn search_is_scoped_and_parses_results() {
        let (server, client) = client().await;
        Mock::given(method("POST"))
            .and(path("/v3/memories/search/"))
            .and(body_json(json!({
                "query": "維妮過敏", "filters": {"user_id": "hearth-household"}, "top_k": 3
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                {"id": "ab12", "memory": "維妮對雞肉過敏", "score": 0.8, "user_id": "hearth-household"}
            ]})))
            .mount(&server)
            .await;
        let found = client.search("維妮過敏", 3).await.unwrap();
        assert_eq!(
            found,
            [Memory {
                id: "ab12".into(),
                memory: "維妮對雞肉過敏".into()
            }]
        );
    }

    async fn mount_list(server: &MockServer, ids: &[&str]) {
        let results: Vec<Value> = ids
            .iter()
            .map(|id| json!({"id": id, "memory": format!("m-{id}")}))
            .collect();
        Mock::given(method("POST"))
            .and(path("/v3/memories/"))
            .and(query_param("page_size", "50"))
            .and(body_json(
                json!({"filters": {"user_id": "hearth-household"}}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"count": ids.len(), "results": results})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn forget_deletes_only_a_unique_prefix_match() {
        let server = MockServer::start().await;
        // Trailing slash in the configured base URL must not double up.
        let client = MemoryClient::new("m0-key".into(), Some(format!("{}/", server.uri())));
        mount_list(&server, &["ab12cd34-1", "ab12cd99-2", "ffee0011-3"]).await;
        Mock::given(method("DELETE"))
            .and(path("/v1/memories/ffee0011-3/"))
            .and(header("authorization", "Token m0-key"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let ForgetOutcome::Ambiguous(both) = client.forget("ab12cd").await.unwrap() else {
            panic!("expected Ambiguous");
        };
        assert_eq!(both.len(), 2);
        assert_eq!(
            client.forget("00000000").await.unwrap(),
            ForgetOutcome::NotFound
        );
        assert_eq!(
            client.forget("FFEE0011").await.unwrap(),
            ForgetOutcome::Forgotten(Memory {
                id: "ffee0011-3".into(),
                memory: "m-ffee0011-3".into()
            })
        );
        let listing = client.list().await.unwrap();
        assert_eq!(listing.total, 3);
        assert_eq!(listing.memories[0].short_id(), "ab12cd34");
    }

    #[test]
    fn id_prefixes_versus_descriptions() {
        assert_eq!(as_id_prefix("[AB12CD34]").as_deref(), Some("ab12cd34"));
        assert_eq!(
            as_id_prefix("ab12cd34-0000").as_deref(),
            Some("ab12cd34-0000")
        );
        assert_eq!(as_id_prefix("ab12cd"), None, "too short");
        assert_eq!(as_id_prefix("維妮過敏那件"), None);
        assert_eq!(as_id_prefix("deadbeef cafe"), None, "spaces: a description");
    }

    #[tokio::test]
    async fn non_json_success_body_is_an_error_not_empty() {
        let (server, client) = client().await;
        Mock::given(path("/v3/memories/search/"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>proxy</html>"))
            .mount(&server)
            .await;
        let err = client.search("x", 3).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Mem0 search response"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn api_errors_surface() {
        let (server, client) = client().await;
        Mock::given(path("/v3/memories/search/"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .mount(&server)
            .await;
        let err = client.search("x", 3).await.unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
    }
}

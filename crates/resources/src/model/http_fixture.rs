//! Client for the deterministic model provider fixture (`fixtures model`). Same streaming and
//! usage semantics as a real provider: NDJSON events `delta`, `usage`, `done`, `error`, read
//! with the same caps as the OpenAI-compatible stream (`sse`).

use serde_json::{Value, json};

use super::{
    EmbedRequest, EmbedResult, EventStream, GenerateRequest, ProviderError, ProviderEvent, auth, embed_cap,
    read_json,
    sse::{self, Dialect, Item},
    vectors,
};

pub struct Fixture {
    base: String,
    http: reqwest::Client,
}

impl Fixture {
    /// `http` comes from `model::http_client` with the private-network egress policy.
    pub fn new(endpoint: String, http: reqwest::Client) -> Self {
        Self {
            base: endpoint.trim_end_matches('/').to_owned(),
            http,
        }
    }

    async fn send(&self, path: &str, hash: &str, body: &Value) -> Result<reqwest::Response, ProviderError> {
        let url = format!("{}/v1/{path}", self.base);
        auth::send(auth::post(&self.http, &url, None, body)?.header("x-request-hash", hash)).await
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let body = json!({
            "model": req.model,
            "system": req.system,
            "messages": req.messages,
            "max_tokens": req.max_tokens,
        });
        let resp = self.send("generate", &req.request_hash, &body).await?;
        Ok(sse::events_with(resp, sse::stream_cap(req.max_tokens), Ndjson))
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        let body = json!({ "model": req.model, "inputs": req.inputs, "dimensions": req.dimensions });
        let resp = self.send("embed", &req.request_hash, &body).await?;
        let v = read_json(resp, embed_cap(req.inputs.len(), req.dimensions)).await?;
        let vectors = vectors(&v["embeddings"], req.inputs.len(), req.dimensions as usize)?;
        let input_tokens = v["input_tokens"]
            .as_i64()
            .ok_or_else(|| ProviderError::ambiguous("fixture embed without usage"))?;
        Ok(EmbedResult {
            vectors,
            input_tokens,
            native: super::Native::default(),
        })
    }
}

struct Ndjson;

impl Dialect for Ndjson {
    fn line(&mut self, line: &[u8]) -> Vec<Item> {
        let Some(text) = std::str::from_utf8(line)
            .ok()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return Vec::new();
        };
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return vec![Err(ProviderError::ambiguous("invalid fixture event"))];
        };
        vec![match v["type"].as_str() {
            Some("delta") => Ok(ProviderEvent::Delta(
                v["text"].as_str().unwrap_or_default().to_owned(),
            )),
            Some("usage") => match (v["input_tokens"].as_i64(), v["output_tokens"].as_i64()) {
                (Some(input), Some(output)) => Ok(ProviderEvent::Usage { input, output }),
                _ => Err(ProviderError::ambiguous("fixture usage without token counts")),
            },
            Some("done") => Ok(ProviderEvent::Done),
            _ => Err(ProviderError::ambiguous("fixture reported an error")),
        }]
    }
}

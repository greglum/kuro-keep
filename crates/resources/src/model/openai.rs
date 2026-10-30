//! OpenAI-compatible adapter: `POST {base}/chat/completions` with `stream: true` (SSE) and
//! `POST {base}/embeddings`. Covers OpenAI, Azure OpenAI (`api-key` header and `api-version`
//! query), Ollama (`/v1`), vLLM and Hugging Face TGI/TEI through connection presets.
//!
//! Charge evidence: only a failure to connect or to build the request is `not_sent`. Every
//! status (4xx included: the request arrived), body failure and timeout is ambiguous.
//! Request and response bodies and provider error text are never logged.

use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use serde_json::{Value, json};

use super::{
    EmbedRequest, EmbedResult, EventStream, GenerateRequest, OpenAiWire, ProviderError, Role, embed_cap,
    read_capped, send_error, sse, status_error,
};
use crate::connection::AuthKind;
use kernel::secret::Secret;

pub struct OpenAi {
    base: String,
    api_version: Option<String>,
    sends_dimensions: bool,
    max_completion_tokens: bool,
    auth: Option<(HeaderName, HeaderValue)>,
    http: reqwest::Client,
}

impl OpenAi {
    /// `secret` is the resolved credential (`None` for auth kind `none`). Errors are fixed
    /// text, never the secret or its reference.
    pub fn new(w: &OpenAiWire, secret: Option<Secret>, http: reqwest::Client) -> Result<Self, &'static str> {
        let auth = match (w.auth.kind, secret) {
            (AuthKind::None, _) => None,
            (_, None) => return Err("connection credential is unavailable"),
            (kind, Some(secret)) => {
                let (name, raw) = match kind {
                    AuthKind::Bearer => (AUTHORIZATION, format!("Bearer {}", secret.expose())),
                    _ => (
                        HeaderName::from_bytes(w.auth.header.as_deref().unwrap_or("").as_bytes())
                            .map_err(|_| "connection auth header is invalid")?,
                        secret.expose().to_owned(),
                    ),
                };
                let mut value =
                    HeaderValue::from_str(&raw).map_err(|_| "connection credential is not a valid header")?;
                value.set_sensitive(true);
                Some((name, value))
            }
        };
        Ok(Self {
            base: w.base_url.trim_end_matches('/').to_owned(),
            api_version: w.api_version.clone(),
            sends_dimensions: w.sends_dimensions,
            max_completion_tokens: w.max_completion_tokens,
            auth,
            http,
        })
    }

    fn post(&self, path: &str, body: &Value) -> Result<reqwest::RequestBuilder, ProviderError> {
        let mut url = url::Url::parse(&format!("{}/{path}", self.base))
            .map_err(|_| ProviderError::not_sent("connection base_url is invalid"))?;
        if let Some(v) = &self.api_version {
            url.query_pairs_mut().append_pair("api-version", v);
        }
        let mut req = self.http.post(url).json(body);
        if let Some((name, value)) = &self.auth {
            req = req.header(name.clone(), value.clone());
        }
        Ok(req)
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let resp = self
            .post("chat/completions", &chat_body(&req, self.max_completion_tokens))?
            .send()
            .await
            .map_err(send_error)?;
        if !resp.status().is_success() {
            return Err(status_error(resp.status()));
        }
        Ok(sse::events(resp, sse::stream_cap(req.max_tokens)))
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        let mut body = json!({ "model": req.model, "input": req.inputs, "encoding_format": "float" });
        if self.sends_dimensions {
            body["dimensions"] = json!(req.dimensions);
        }
        let resp = self.post("embeddings", &body)?.send().await.map_err(send_error)?;
        if !resp.status().is_success() {
            return Err(status_error(resp.status()));
        }
        let body = read_capped(resp, embed_cap(req.inputs.len(), req.dimensions)).await?;
        let v: Value = serde_json::from_slice(&body)
            .map_err(|_| ProviderError::ambiguous("invalid provider embed body"))?;
        embed_result(&v, req.inputs.len(), req.dimensions as usize)
    }
}

/// OpenAI and Azure OpenAI take `max_completion_tokens` (reasoning models refuse the deprecated
/// `max_tokens`); vLLM, Ollama and TGI take `max_tokens`.
fn chat_body(req: &GenerateRequest, max_completion_tokens: bool) -> Value {
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    if let Some(system) = &req.system {
        messages.push(json!({ "role": "system", "content": system }));
    }
    for m in &req.messages {
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        messages.push(json!({ "role": role, "content": m.content }));
    }
    let cap = if max_completion_tokens {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    body[cap] = json!(req.max_tokens);
    body
}

/// `data[].embedding` ordered by `index`, with `usage.prompt_tokens`. The shape must match the
/// request exactly; a server that ignored `dimensions` fails here.
fn embed_result(v: &Value, inputs: usize, dims: usize) -> Result<EmbedResult, ProviderError> {
    let data = v["data"]
        .as_array()
        .ok_or_else(|| ProviderError::ambiguous("provider embed without data"))?;
    let mut vectors: Vec<Option<Vec<f32>>> = vec![None; inputs];
    for item in data {
        let slot = item["index"]
            .as_u64()
            .and_then(|i| vectors.get_mut(usize::try_from(i).ok()?))
            .ok_or_else(|| ProviderError::ambiguous("provider embed index out of range"))?;
        let vector: Vec<f32> = serde_json::from_value(item["embedding"].clone())
            .map_err(|_| ProviderError::ambiguous("invalid provider embedding"))?;
        if vector.len() != dims || slot.replace(vector).is_some() {
            return Err(ProviderError::ambiguous("provider embed shape mismatch"));
        }
    }
    let vectors: Vec<Vec<f32>> = vectors
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| ProviderError::ambiguous("provider embed shape mismatch"))?;
    let input_tokens = v["usage"]["prompt_tokens"]
        .as_i64()
        .filter(|t| *t >= 0)
        .ok_or_else(|| ProviderError::ambiguous("provider embed without usage"))?;
    Ok(EmbedResult {
        vectors,
        input_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_results_follow_index_and_check_shape() {
        let v = json!({
            "data": [
                { "index": 1, "embedding": [0.0, 1.0] },
                { "index": 0, "embedding": [1.0, 0.0] },
            ],
            "usage": { "prompt_tokens": 4, "total_tokens": 4 },
        });
        let r = embed_result(&v, 2, 2).expect("valid");
        assert_eq!(r.vectors, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        assert_eq!(r.input_tokens, 4);
        assert!(embed_result(&v, 2, 3).is_err(), "dimension mismatch");
        assert!(embed_result(&v, 3, 2).is_err(), "missing vector");
        let mut no_usage = v.clone();
        no_usage["usage"] = Value::Null;
        assert!(embed_result(&no_usage, 2, 2).is_err());
    }
}

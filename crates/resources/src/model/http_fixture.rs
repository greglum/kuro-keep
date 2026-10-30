//! Client for the deterministic model provider fixture (`fixtures model`). Same streaming and
//! usage semantics as a real provider: NDJSON events `delta`, `usage`, `done`, `error`.

use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};

use super::{EmbedRequest, EmbedResult, EventStream, GenerateRequest, ProviderError, ProviderEvent};

pub struct Fixture {
    base: String,
    http: reqwest::Client,
}

fn kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "fixture request timed out"
    } else if e.is_connect() {
        "fixture connection failed"
    } else if e.is_body() || e.is_decode() {
        "fixture body failed"
    } else {
        "fixture request failed"
    }
}

fn send_error(e: reqwest::Error) -> ProviderError {
    // A refused connection proves no request bytes reached the provider.
    if e.is_connect() {
        ProviderError::not_sent(kind(&e))
    } else {
        ProviderError::ambiguous(kind(&e))
    }
}

impl Fixture {
    pub fn new(endpoint: String, timeout: Duration) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5).min(timeout))
            .read_timeout(timeout)
            .build()
            .map_err(|e| format!("cannot build fixture client: {e}"))?;
        Ok(Self {
            base: endpoint.trim_end_matches('/').to_owned(),
            http,
        })
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let body = json!({
            "model": req.model,
            "system": req.system,
            "messages": req.messages,
            "max_tokens": req.max_tokens,
        });
        let resp = self
            .http
            .post(format!("{}/v1/generate", self.base))
            .header("x-request-hash", &req.request_hash)
            .json(&body)
            .send()
            .await
            .map_err(send_error)?;
        if !resp.status().is_success() {
            return Err(ProviderError::ambiguous("fixture returned a non-success status"));
        }
        let bytes = resp.bytes_stream();
        let state = (bytes, Vec::<u8>::new(), false);
        let stream = futures::stream::unfold(state, |(mut bytes, mut buf, finished)| async move {
            if finished {
                return None;
            }
            loop {
                if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    let item = parse_line(&line);
                    let stop = !matches!(
                        item,
                        Some(Ok(ProviderEvent::Delta(_) | ProviderEvent::Usage { .. }))
                    );
                    match item {
                        Some(it) => return Some((it, (bytes, buf, stop))),
                        None => continue,
                    }
                }
                match bytes.next().await {
                    Some(Ok(chunk)) => buf.extend_from_slice(&chunk),
                    Some(Err(e)) => {
                        return Some((Err(ProviderError::ambiguous(kind(&e))), (bytes, buf, true)));
                    }
                    None => return None,
                }
            }
        });
        Ok(Box::pin(stream))
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        let body = json!({ "model": req.model, "inputs": req.inputs, "dimensions": req.dimensions });
        let resp = self
            .http
            .post(format!("{}/v1/embed", self.base))
            .header("x-request-hash", &req.request_hash)
            .json(&body)
            .send()
            .await
            .map_err(send_error)?;
        if !resp.status().is_success() {
            return Err(ProviderError::ambiguous("fixture returned a non-success status"));
        }
        let v: Value = resp
            .json()
            .await
            .map_err(|e| ProviderError::ambiguous(kind(&e)))?;
        let vectors: Vec<Vec<f32>> = serde_json::from_value(v["embeddings"].clone())
            .map_err(|_| ProviderError::ambiguous("invalid fixture embeddings"))?;
        let input_tokens = v["input_tokens"]
            .as_i64()
            .ok_or_else(|| ProviderError::ambiguous("fixture embed without usage"))?;
        if vectors.len() != req.inputs.len() || vectors.iter().any(|x| x.len() != req.dimensions as usize) {
            return Err(ProviderError::ambiguous("fixture embed shape mismatch"));
        }
        Ok(EmbedResult {
            vectors,
            input_tokens,
        })
    }
}

fn parse_line(line: &[u8]) -> Option<Result<ProviderEvent, ProviderError>> {
    let text = std::str::from_utf8(line).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Some(Err(ProviderError::ambiguous("invalid fixture event"))),
    };
    Some(match v["type"].as_str() {
        Some("delta") => Ok(ProviderEvent::Delta(
            v["text"].as_str().unwrap_or_default().to_owned(),
        )),
        Some("usage") => match (v["input_tokens"].as_i64(), v["output_tokens"].as_i64()) {
            (Some(input), Some(output)) => Ok(ProviderEvent::Usage { input, output }),
            _ => Err(ProviderError::ambiguous("fixture usage without token counts")),
        },
        Some("done") => Ok(ProviderEvent::Done),
        _ => Err(ProviderError::ambiguous("fixture reported an error")),
    })
}

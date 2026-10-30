//! Client for the deterministic model provider fixture (`fixtures model`). Same streaming and
//! usage semantics as a real provider: NDJSON events `delta`, `usage`, `done`, `error`.

use futures::StreamExt;
use serde_json::{Value, json};

use super::{
    EmbedRequest, EmbedResult, EventStream, GenerateRequest, ProviderError, ProviderEvent, body_error,
    embed_cap, read_capped, send_error, sse, status_error,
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
            return Err(status_error(resp.status()));
        }
        // The same caps as the OpenAI-compatible stream (`sse`): past either, the stream is
        // ambiguous, since the request arrived.
        let state = (
            resp.bytes_stream(),
            Vec::<u8>::new(),
            false,
            sse::stream_cap(req.max_tokens),
        );
        let stream =
            futures::stream::unfold(state, |(mut bytes, mut buf, finished, mut budget)| async move {
                if finished {
                    return None;
                }
                loop {
                    if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = buf.drain(..=pos).collect();
                        let item = parse_line(&line);
                        let stop = !matches!(
                            item,
                            Some(Ok(ProviderEvent::Delta(_)
                                | ProviderEvent::Usage { .. }
                                | ProviderEvent::Native(_)))
                        );
                        match item {
                            Some(it) => return Some((it, (bytes, buf, stop, budget))),
                            None => continue,
                        }
                    }
                    if buf.len() > sse::MAX_LINE {
                        let err = Err(ProviderError::ambiguous("fixture event too large"));
                        return Some((err, (bytes, buf, true, budget)));
                    }
                    match bytes.next().await {
                        Some(Ok(chunk)) if chunk.len() > budget => {
                            let err = Err(ProviderError::ambiguous("fixture stream too large"));
                            return Some((err, (bytes, buf, true, budget)));
                        }
                        Some(Ok(chunk)) => {
                            budget -= chunk.len();
                            buf.extend_from_slice(&chunk);
                        }
                        Some(Err(e)) => {
                            return Some((Err(body_error(&e)), (bytes, buf, true, budget)));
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
            return Err(status_error(resp.status()));
        }
        let body = read_capped(resp, embed_cap(req.inputs.len(), req.dimensions)).await?;
        let v: Value = serde_json::from_slice(&body)
            .map_err(|_| ProviderError::ambiguous("invalid fixture embeddings"))?;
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
            native: super::Native::default(),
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

//! Cohere v2 adapter: `POST {base}/v2/chat` with `stream: true` (SSE) and `POST {base}/v2/embed`,
//! bearer auth. The system prompt is the first message with role `system`; the output cap is
//! `max_tokens`.
//!
//! Chat events: `content-delta` carries `delta.message.content.text`; `message-end` carries
//! `delta.finish_reason` and `delta.usage`, then ends the stream. Usage is `billed_units` (what
//! Cohere charges), not `tokens`. Other event types (`message-start`, `content-start`,
//! `content-end`, citations, tool events) are ignored. A stream that stops before `message-end`
//! is unresolved.
//!
//! Embed sends `input_type` from the purpose (`search_document` or `search_query`),
//! `embedding_types: ["float"]`, and `output_dimension` only for models named `embed-v{N}` with
//! N >= 4 (Cohere documents the field for `embed-v4` and newer; DECISIONS.md). Other models get
//! their native dimension, and the response is still checked against the resource's dimensions.
//! Charge evidence follows `openai.rs`.

use serde_json::{Value, json};

use super::{
    AuthHeader, EmbedPurpose, EmbedRequest, EmbedResult, EventStream, GenerateRequest, HttpWire, Native,
    ProviderError, ProviderEvent, Role, auth, embed_cap, read_capped,
    sse::{self, Dialect, Item},
};

/// Finish reasons that end a message normally; `ERROR`, `TIMEOUT` and unknown ones are failures.
const NORMAL_FINISH: &[&str] = &["COMPLETE", "STOP_SEQUENCE", "MAX_TOKENS", "TOOL_CALL"];

pub struct Cohere {
    base: String,
    auth: Option<AuthHeader>,
    http: reqwest::Client,
}

impl Cohere {
    pub fn new(w: &HttpWire, auth: Option<AuthHeader>, http: reqwest::Client) -> Self {
        Self {
            base: w.base_url.trim_end_matches('/').to_owned(),
            auth,
            http,
        }
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let url = format!("{}/v2/chat", self.base);
        let builder = auth::post(&self.http, &url, self.auth.as_ref(), &chat_body(&req))?;
        let resp = auth::send(builder).await?;
        Ok(sse::events_with(resp, sse::stream_cap(req.max_tokens), Events))
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        let mut body = json!({
            "model": req.model,
            "texts": req.inputs,
            "input_type": match req.purpose {
                EmbedPurpose::Document => "search_document",
                EmbedPurpose::Query => "search_query",
            },
            "embedding_types": ["float"],
        });
        if takes_output_dimension(&req.model) {
            body["output_dimension"] = json!(req.dimensions);
        }
        let url = format!("{}/v2/embed", self.base);
        let resp = auth::send(auth::post(&self.http, &url, self.auth.as_ref(), &body)?).await?;
        let body = read_capped(resp, embed_cap(req.inputs.len(), req.dimensions)).await?;
        let v: Value = serde_json::from_slice(&body)
            .map_err(|_| ProviderError::ambiguous("invalid provider embed body"))?;
        embed_result(&v, req.inputs.len(), req.dimensions as usize)
    }
}

/// `embed-v4.0`, `embed-v5.0-fast` and later take `output_dimension`; `embed-english-v3.0` and
/// other names do not.
fn takes_output_dimension(model: &str) -> bool {
    model
        .strip_prefix("embed-v")
        .map(|rest| rest.split(['.', '-']).next().unwrap_or(""))
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 4)
}

fn chat_body(req: &GenerateRequest) -> Value {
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
    json!({
        "model": req.model,
        "messages": messages,
        "max_tokens": req.max_tokens,
        "stream": true,
    })
}

/// `embeddings.float` in input order, each of `dims` floats, with `meta.billed_units.input_tokens`.
fn embed_result(v: &Value, inputs: usize, dims: usize) -> Result<EmbedResult, ProviderError> {
    let vectors: Vec<Vec<f32>> = serde_json::from_value(v["embeddings"]["float"].clone())
        .map_err(|_| ProviderError::ambiguous("invalid provider embedding"))?;
    if vectors.len() != inputs || vectors.iter().any(|x| x.len() != dims) {
        return Err(ProviderError::ambiguous("provider embed shape mismatch"));
    }
    let input_tokens = sse::count(&v["meta"]["billed_units"]["input_tokens"])
        .ok_or_else(|| ProviderError::ambiguous("provider embed without usage"))?;
    Ok(EmbedResult {
        vectors,
        input_tokens,
        native: Native::counts(&v["meta"], &["billed_units.input_tokens", "tokens.input_tokens"])
            .unwrap_or_default(),
    })
}

struct Events;

impl Dialect for Events {
    fn line(&mut self, line: &[u8]) -> Vec<Item> {
        let v = match sse::data(line) {
            None => return Vec::new(),
            Some(Err(e)) => return vec![Err(e)],
            Some(Ok(v)) => v,
        };
        match v["type"].as_str().unwrap_or_default() {
            "content-delta" => match v["delta"]["message"]["content"]["text"].as_str() {
                Some(t) if !t.is_empty() => vec![Ok(ProviderEvent::Delta(t.to_owned()))],
                _ => Vec::new(),
            },
            "message-end" => {
                let d = &v["delta"];
                if !d["error"].is_null()
                    || !d["finish_reason"]
                        .as_str()
                        .is_some_and(|r| NORMAL_FINISH.contains(&r))
                {
                    return vec![Err(ProviderError::ambiguous("provider finished with an error"))];
                }
                let mut out = Vec::new();
                let reason = d["finish_reason"].as_str().unwrap_or_default();
                out.extend(Native::finish(reason).map(|n| Ok(ProviderEvent::Native(n))));
                let paths = &["tokens.input_tokens", "tokens.output_tokens", "cached_tokens"];
                out.extend(Native::counts(&d["usage"], paths).map(|n| Ok(ProviderEvent::Native(n))));
                let billed = &d["usage"]["billed_units"];
                if !billed.is_null() {
                    out.push(
                        match (
                            sse::count(&billed["input_tokens"]),
                            sse::count(&billed["output_tokens"]),
                        ) {
                            (Some(input), Some(output)) => Ok(ProviderEvent::Usage { input, output }),
                            _ => Err(ProviderError::ambiguous("provider usage without token counts")),
                        },
                    );
                }
                out.push(Ok(ProviderEvent::Done));
                out
            }
            _ if !v["error"].is_null() || v["type"] == "error" => vec![Err(ProviderError::ambiguous(
                "provider reported an error mid-stream",
            ))],
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_dimension_goes_to_embed_v4_and_later() {
        for yes in ["embed-v4.0", "embed-v5.0-fast", "embed-v12"] {
            assert!(takes_output_dimension(yes), "{yes}");
        }
        for no in [
            "embed-english-v3.0",
            "embed-multilingual-light-v3.0",
            "embed-v3.0",
            "command-r",
        ] {
            assert!(!takes_output_dimension(no), "{no}");
        }
    }

    #[test]
    fn maps_deltas_and_billed_usage() {
        let mut d = Events;
        let out: Vec<_> = [
            r#"data: {"type":"message-start","id":"x","delta":{"message":{"role":"assistant"}}}"#,
            r#"data: {"type":"content-delta","index":0,"delta":{"message":{"content":{"text":"LL"}}}}"#,
            r#"data: {"type":"message-end","delta":{"finish_reason":"MAX_TOKENS","usage":{"billed_units":{"input_tokens":5.0,"output_tokens":26},"tokens":{"input_tokens":71,"output_tokens":26}}}}"#,
        ]
        .iter()
        .flat_map(|l| d.line(l.as_bytes()))
        .map(|r| r.expect("ok"))
        .collect();
        assert_eq!(
            out,
            vec![
                ProviderEvent::Delta("LL".into()),
                Native::event(Some("MAX_TOKENS"), &[]),
                Native::event(None, &[("tokens.input_tokens", 71), ("tokens.output_tokens", 26)]),
                ProviderEvent::Usage { input: 5, output: 26 },
                ProviderEvent::Done,
            ]
        );
    }

    #[test]
    fn bad_finishes_and_errors_are_ambiguous() {
        for line in [
            r#"data: {"type":"message-end","delta":{"finish_reason":"ERROR"}}"#,
            r#"data: {"type":"message-end","delta":{"finish_reason":"COMPLETE","usage":{"billed_units":{"input_tokens":-1}}}}"#,
            r#"data: {"type":"error","error":{"message":"x"}}"#,
        ] {
            let out = Events.line(line.as_bytes());
            let err = out.iter().find_map(|r| r.as_ref().err()).expect(line);
            assert!(!err.no_charge_proof, "{line}");
        }
    }

    #[test]
    fn embed_results_need_shape_and_billed_tokens() {
        let v = json!({ "embeddings": { "float": [[1.0, 0.0], [0.0, 1.0]] }, "meta": { "billed_units": { "input_tokens": 3 } } });
        assert_eq!(embed_result(&v, 2, 2).expect("valid").input_tokens, 3);
        assert!(embed_result(&v, 2, 3).is_err());
        assert!(embed_result(&json!({ "embeddings": v["embeddings"] }), 2, 2).is_err());
    }
}

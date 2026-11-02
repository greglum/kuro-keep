//! Gemini adapter for the Gemini API and Vertex AI. Generation posts
//! `{base}/models/{model}:streamGenerateContent?alt=sse` (Gemini API, base
//! `https://generativelanguage.googleapis.com/v1beta`) or
//! `{base}/publishers/google/models/{model}:streamGenerateContent?alt=sse` (Vertex AI, base
//! `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}`).
//! The system prompt is `systemInstruction`, turns are `contents` with roles `user` and `model`,
//! and the output cap is `generationConfig.maxOutputTokens`. Embeddings are in `gemini_embed`.
//!
//! The stream has no end marker: each `data:` chunk is a `GenerateContentResponse`, the last
//! candidate chunk carries `finishReason`, and `usageMetadata` may repeat on every chunk (each
//! count keeps its largest value, `keep_larger`). A stream that ends cleanly after a normal finish reason gets `Done`; one that
//! ends without a finish reason stays unresolved. Charge evidence follows `openai.rs`.

use serde_json::{Value, json};

use super::{
    AuthHeader, EmbedRequest, EmbedResult, EventStream, GenerateRequest, HttpWire, Native, ProviderError,
    ProviderEvent, Role, auth, gemini_embed,
    sse::{self, Dialect, Item},
};

/// Finish reasons that end a candidate normally. Safety and policy stops are billed and end
/// normally, like OpenAI's `content_filter`. `OTHER`, malformed tool calls and anything unknown
/// are failures.
const NORMAL_FINISH: &[&str] = &[
    "STOP",
    "MAX_TOKENS",
    "SAFETY",
    "RECITATION",
    "LANGUAGE",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "IMAGE_SAFETY",
    "CONTINUATION",
];

pub struct Gemini {
    pub(super) base: String,
    pub(super) vertex: bool,
    pub(super) auth: Option<AuthHeader>,
    pub(super) http: reqwest::Client,
}

impl Gemini {
    pub fn new(w: &HttpWire, vertex: bool, auth: Option<AuthHeader>, http: reqwest::Client) -> Self {
        Self {
            base: w.base_url.trim_end_matches('/').to_owned(),
            vertex,
            auth,
            http,
        }
    }

    /// `{base}/models/{model}:{method}` or the Vertex publisher path. The model name is
    /// operator-set; one that is not a plain path segment is refused before sending.
    pub(super) fn url(&self, model: &str, method: &str) -> Result<String, ProviderError> {
        let plain = !model.is_empty()
            && model.len() <= 128
            && model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '@'));
        if !plain {
            return Err(ProviderError::not_sent("model name is not a plain path segment"));
        }
        let prefix = if self.vertex {
            "publishers/google/models"
        } else {
            "models"
        };
        Ok(format!("{}/{prefix}/{model}:{method}", self.base))
    }

    pub async fn generate(&self, req: GenerateRequest) -> Result<EventStream, ProviderError> {
        let url = format!("{}?alt=sse", self.url(&req.model, "streamGenerateContent")?);
        let builder = auth::post(&self.http, &url, self.auth.as_ref(), &body(&req))?;
        let resp = auth::send(builder).await?;
        Ok(sse::events_with(
            resp,
            sse::stream_cap(req.max_tokens),
            Events::default(),
        ))
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        gemini_embed::embed(self, req).await
    }
}

fn body(req: &GenerateRequest) -> Value {
    let contents: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let role = match m.role {
                Role::User => "user",
                Role::Assistant => "model",
            };
            json!({ "role": role, "parts": [{ "text": m.content }] })
        })
        .collect();
    let mut body = json!({
        "contents": contents,
        "generationConfig": { "maxOutputTokens": req.max_tokens },
    });
    if let Some(system) = &req.system {
        body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
    }
    // Admission checked the option against the resource's flags and its documented range.
    if let Some(tc) = req
        .provider_options
        .as_ref()
        .and_then(|o| o.gemini.as_ref())
        .and_then(|o| o.thinking_config)
    {
        body["generationConfig"]["thinkingConfig"] = json!(tc);
    }
    // Decisions: JSON output held to the schema. `responseJsonSchema` is documented on both the
    // Gemini API and Vertex AI v1 (see DECISIONS.md). The schema arrives without `maxLength`;
    // Gemini's copy also keeps `enum` only where Gemini documents it. The middleware enforces both.
    if let Some(rs) = &req.response_schema {
        body["generationConfig"]["responseMimeType"] = json!("application/json");
        body["generationConfig"]["responseJsonSchema"] =
            crate::decide::provider_schema::for_gemini(&rs.schema);
    }
    body
}

/// Prompt tokens (plus tool-use prompt tokens) in; candidate plus thinking tokens out, since
/// thinking is billed as output. A chunk whose usage lacks either count (intermediate chunks
/// often carry only the prompt count) leaves the last complete usage in place. Once a finish
/// reason was seen (`finished`), a missing candidate count is 0: a thinking model that spends
/// its whole output cap on thoughts finishes with no candidate tokens and omits the field.
fn usage(m: &Value, finished: bool) -> Option<ProviderEvent> {
    let extra = |k: &str| sse::count(&m[k]).unwrap_or(0);
    let prompt = sse::count(&m["promptTokenCount"])?;
    let candidates = match &m["candidatesTokenCount"] {
        Value::Null if finished => 0,
        c => sse::count(c)?,
    };
    Some(ProviderEvent::Usage {
        input: prompt.saturating_add(extra("toolUsePromptTokenCount")),
        output: candidates.saturating_add(extra("thoughtsTokenCount")),
    })
}

#[derive(Default)]
struct Events {
    finished: bool,
    usage: Option<ProviderEvent>,
}

impl Events {
    /// A later complete usage replaces an earlier one unless it reports fewer output tokens:
    /// a trailing chunk with a smaller count must not lower what the call is billed.
    fn keep_larger(&mut self, u: ProviderEvent) {
        let out = |e: &ProviderEvent| match e {
            ProviderEvent::Usage { output, .. } => *output,
            _ => 0,
        };
        if self.usage.as_ref().is_none_or(|old| out(&u) >= out(old)) {
            self.usage = Some(u);
        }
    }
}

impl Dialect for Events {
    fn line(&mut self, line: &[u8]) -> Vec<Item> {
        let v = match sse::data(line) {
            None => return Vec::new(),
            Some(Err(e)) => return vec![Err(e)],
            Some(Ok(v)) => v,
        };
        if !v["error"].is_null() {
            return vec![Err(ProviderError::ambiguous(
                "provider reported an error mid-stream",
            ))];
        }
        let mut out = Vec::new();
        let candidate = &v["candidates"][0];
        if let Some(parts) = candidate["content"]["parts"].as_array() {
            for p in parts {
                if p["thought"] == true {
                    continue;
                }
                if let Some(t) = p["text"].as_str()
                    && !t.is_empty()
                {
                    out.push(Ok(ProviderEvent::Delta(t.to_owned())));
                }
            }
        }
        if let Some(reason) = candidate["finishReason"].as_str() {
            if !NORMAL_FINISH.contains(&reason) {
                out.push(Err(ProviderError::ambiguous("provider finished with an error")));
                return out;
            }
            self.finished = true;
            out.extend(Native::finish(reason).map(|n| Ok(ProviderEvent::Native(n))));
        }
        let paths = &[
            "cachedContentTokenCount",
            "thoughtsTokenCount",
            "toolUsePromptTokenCount",
        ];
        out.extend(Native::counts(&v["usageMetadata"], paths).map(|n| Ok(ProviderEvent::Native(n))));
        if let Some(u) = usage(&v["usageMetadata"], self.finished) {
            self.keep_larger(u);
        }
        out
    }

    /// The body ended cleanly: a normal finish ends the stream, with the last usage seen.
    fn end(&mut self) -> Vec<Item> {
        if !self.finished {
            return Vec::new();
        }
        let mut out: Vec<Item> = self.usage.take().into_iter().map(Ok).collect();
        out.push(Ok(ProviderEvent::Done));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_parts_usage_and_a_clean_end() {
        let mut d = Events::default();
        let mut out = Vec::new();
        for line in [
            r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Hi"},{"text":"plan","thought":true}]}}],"usageMetadata":{"promptTokenCount":5}}"#,
            r#"data: {"candidates":[{"content":{"parts":[{"text":" there"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"thoughtsTokenCount":3}}"#,
        ] {
            out.extend(d.line(line.as_bytes()));
        }
        out.extend(d.end());
        let ok: Vec<_> = out.into_iter().map(|r| r.expect("ok")).collect();
        assert_eq!(
            ok,
            vec![
                ProviderEvent::Delta("Hi".into()),
                ProviderEvent::Delta(" there".into()),
                Native::event(Some("STOP"), &[]),
                Native::event(None, &[("thoughtsTokenCount", 3)]),
                ProviderEvent::Usage { input: 5, output: 5 },
                ProviderEvent::Done,
            ]
        );
        // A later usage with a smaller output count never lowers the bill.
        let mut d = Events::default();
        d.line(br#"data: {"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":9}}"#);
        d.line(br#"data: {"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}"#);
        assert_eq!(
            d.end().into_iter().map(|r| r.expect("ok")).collect::<Vec<_>>(),
            vec![ProviderEvent::Usage { input: 5, output: 9 }, ProviderEvent::Done]
        );
        // No finish reason: the end adds nothing, so the caller records the stream as ended early.
        let mut d = Events::default();
        d.line(br#"data: {"candidates":[{"content":{"parts":[{"text":"x"}]}}]}"#);
        assert!(d.end().is_empty());
        // Usage without both counts is no usage: the stream ends `Done` and stays unresolved.
        let mut d = Events::default();
        d.line(br#"data: {"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":"x","candidatesTokenCount":1}}"#);
        assert!(matches!(d.end().as_slice(), [Ok(ProviderEvent::Done)]));
        // A thinking model that spent the cap on thoughts: no candidate count after the finish.
        let mut d = Events::default();
        d.line(br#"data: {"candidates":[{"finishReason":"MAX_TOKENS"}],"usageMetadata":{"promptTokenCount":7,"thoughtsTokenCount":40}}"#);
        assert_eq!(
            d.end().into_iter().map(|r| r.expect("ok")).collect::<Vec<_>>(),
            vec![ProviderEvent::Usage { input: 7, output: 40 }, ProviderEvent::Done]
        );
        // Before any finish reason, a missing candidate count is still no usage.
        let mut d = Events::default();
        d.line(br#"data: {"candidates":[{"content":{"parts":[{"text":"x"}]}}],"usageMetadata":{"promptTokenCount":7}}"#);
        d.line(br#"data: {"candidates":[{"finishReason":"STOP"}]}"#);
        assert!(matches!(d.end().as_slice(), [Ok(ProviderEvent::Done)]));
    }

    #[test]
    fn errors_and_bad_finishes_are_ambiguous() {
        for line in [
            r#"data: {"error":{"code":500,"message":"internal","status":"INTERNAL"}}"#,
            r#"data: {"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#,
        ] {
            let mut d = Events::default();
            let mut out = d.line(line.as_bytes());
            out.extend(d.end());
            let err = out.iter().find_map(|r| r.as_ref().err()).expect(line);
            assert!(!err.no_charge_proof, "{line}");
        }
    }
}

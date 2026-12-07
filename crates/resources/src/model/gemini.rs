//! Gemini adapter for the Gemini API and Vertex AI. Generation posts
//! `{base}/models/{model}:streamGenerateContent?alt=sse` (Gemini API, base
//! `https://generativelanguage.googleapis.com/v1beta`) or
//! `{base}/publishers/google/models/{model}:streamGenerateContent?alt=sse` (Vertex AI, base
//! `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}`).
//! The system prompt is `systemInstruction`, turns are `contents` with roles `user` and `model`,
//! and the output cap is `generationConfig.maxOutputTokens`. Embeddings are in `gemini_embed`.
//!
//! The stream has no end marker: each `data:` chunk is a `GenerateContentResponse`, the last
//! candidate chunk carries `finishReason`, and `usageMetadata` may repeat on every chunk. The
//! winning usage snapshot keeps its native counts. A clean stream with a normal finish reason
//! gets `Done`. A stream without a finish reason stays unresolved. A blocked prompt has no
//! candidate, so its `promptFeedback.blockReason` is the finish reason. Charge evidence follows
//! `openai.rs`.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use super::{
    AuthHeader, EmbedRequest, EmbedResult, EventStream, GenerateRequest, HttpWire, Native, ProviderError,
    ProviderEvent, Role, ToolCallDelta, ToolChoice, auth, gemini_embed,
    sse::{self, Dialect, Item},
    tools::parse_arguments_object,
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

/// Prompt block reasons that end a stream with no candidates normally: the documented ones that
/// are also content-filter finish reasons in `NORMAL_FINISH`. `OTHER`, unspecified and unknown
/// reasons are not a finish.
const PROMPT_BLOCK: &[&str] = &["SAFETY", "BLOCKLIST", "PROHIBITED_CONTENT", "IMAGE_SAFETY"];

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
        let payload = body(&req)?;
        let builder = auth::post(&self.http, &url, self.auth.as_ref(), &payload)?;
        let resp = auth::send(auth::with_trace(builder, req.trace.as_ref())).await?;
        Ok(sse::events_with(
            resp,
            sse::stream_cap(req.max_tokens),
            Events::new(),
        ))
    }

    pub async fn embed(&self, req: EmbedRequest) -> Result<EmbedResult, ProviderError> {
        gemini_embed::embed(self, req).await
    }
}

pub(crate) fn body(req: &GenerateRequest) -> Result<Value, ProviderError> {
    let mut contents: Vec<Value> = Vec::with_capacity(req.messages.len());
    let mut pending_calls: Vec<(&str, &str)> = Vec::new();
    let mut pending_results: Vec<(Option<&str>, &str, &str)> = Vec::new();
    let flush_responses = |contents: &mut Vec<Value>,
                           calls: &mut Vec<(&str, &str)>,
                           results: &mut Vec<(Option<&str>, &str, &str)>| {
        if results.is_empty() {
            return;
        }
        let mut by_id: HashMap<&str, &str> = HashMap::new();
        for (id, _, content) in results.iter() {
            if let Some(id) = id {
                by_id.insert(*id, *content);
            }
        }
        let mut parts: Vec<Value> = Vec::with_capacity(results.len());
        if !calls.is_empty() {
            // Emit Gemini functionResponse parts in the exact order of the preceding model's
            // functionCall parts, always deriving the function name from the original call.
            for (call_id, call_name) in calls.drain(..) {
                if let Some(content) = by_id.remove(call_id) {
                    parts.push(json!({
                        "functionResponse": {
                            "name": call_name,
                            "response": { "result": content },
                        }
                    }));
                }
            }
        }
        for (id, fallback_name, content) in results.drain(..) {
            if id.is_none_or(|k| by_id.contains_key(k)) {
                parts.push(json!({
                    "functionResponse": {
                        "name": fallback_name,
                        "response": { "result": content },
                    }
                }));
            }
        }
        if !parts.is_empty() {
            contents.push(json!({ "role": "user", "parts": parts }));
        }
    };
    for m in &req.messages {
        match m.role {
            Role::Tool => {
                pending_results.push((
                    m.tool_call_id.as_deref(),
                    m.tool_name.as_deref().unwrap_or("tool"),
                    m.content.as_str(),
                ));
            }
            Role::User => {
                flush_responses(&mut contents, &mut pending_calls, &mut pending_results);
                contents.push(json!({ "role": "user", "parts": [{ "text": m.content }] }));
            }
            Role::Assistant => {
                flush_responses(&mut contents, &mut pending_calls, &mut pending_results);
                pending_calls.clear();
                let mut parts = Vec::new();
                if !m.content.is_empty() || m.tool_calls.is_empty() {
                    parts.push(json!({ "text": m.content }));
                }
                for tc in &m.tool_calls {
                    pending_calls.push((tc.id.as_str(), tc.name.as_str()));
                    let mut part = json!({
                        "functionCall": {
                            "name": tc.name,
                            "args": Value::Object(parse_arguments_object(&tc.arguments)?),
                        }
                    });
                    if let Some(sig) = &tc.thought_signature {
                        part["thoughtSignature"] = json!(sig);
                    }
                    parts.push(part);
                }
                contents.push(json!({ "role": "model", "parts": parts }));
            }
        }
    }
    flush_responses(&mut contents, &mut pending_calls, &mut pending_results);
    let mut body = json!({
        "contents": contents,
        "generationConfig": { "maxOutputTokens": req.max_tokens },
    });
    if let Some(system) = &req.system {
        body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
    }
    if !req.tools.is_empty() {
        let decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let mut d = json!({
                    "name": t.name,
                    "parameters": crate::decide::provider_schema::for_gemini(&t.parameters),
                });
                if let Some(desc) = &t.description {
                    d["description"] = json!(desc);
                }
                d
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": decls }]);
        if let Some(choice) = &req.tool_choice {
            body["toolConfig"] = match choice {
                ToolChoice::Auto => json!({ "functionCallingConfig": { "mode": "AUTO" } }),
                ToolChoice::None => json!({ "functionCallingConfig": { "mode": "NONE" } }),
                ToolChoice::Required => json!({ "functionCallingConfig": { "mode": "ANY" } }),
                ToolChoice::Named { name } => json!({
                    "functionCallingConfig": {
                        "mode": "ANY",
                        "allowedFunctionNames": [name],
                    }
                }),
            };
        }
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
    // Structured output: JSON object or JSON schema (`responseJsonSchema` is documented on both
    // the Gemini API and Vertex AI v1). Send an explicit object-root schema for
    // `JsonObject` so Gemini cannot return arrays or scalars under `application/json`.
    if let Some(rf) = &req.response_format {
        body["generationConfig"]["responseMimeType"] = json!("application/json");
        body["generationConfig"]["responseJsonSchema"] = match rf {
            super::ResponseFormat::JsonObject => json!({ "type": "object" }),
            super::ResponseFormat::JsonSchema(rs) => crate::decide::provider_schema::for_gemini(&rs.schema),
        };
    }
    super::sampling::apply_flat(
        &mut body["generationConfig"],
        &req.sampling,
        "temperature",
        "topP",
        "stopSequences",
    );
    Ok(body)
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

struct UsageSnapshot {
    usage: ProviderEvent,
    native: Option<Native>,
}

struct Events {
    finished: bool,
    /// A candidate was seen: only its finish reason ends the stream.
    candidate: bool,
    /// A listed prompt block. It is the finish only if the body ends with no candidate seen.
    block: Option<String>,
    /// The usage for that finish. A block may report no output count.
    block_usage: Option<UsageSnapshot>,
    usage: Option<UsageSnapshot>,
    next_tool: usize,
    call_prefix: String,
}

impl Events {
    fn new() -> Self {
        Self {
            finished: false,
            candidate: false,
            block: None,
            block_usage: None,
            usage: None,
            next_tool: 0,
            call_prefix: super::tools::generated_id("call", uuid::Uuid::new_v4()),
        }
    }
}

/// Prefer more output tokens, then more input tokens, along with that chunk's native counts.
fn keep_larger(kept: &mut Option<UsageSnapshot>, next: Option<UsageSnapshot>) {
    let key = |s: &UsageSnapshot| match s.usage {
        ProviderEvent::Usage { input, output } => (output, input),
        _ => (0, 0),
    };
    if let Some(next) = next
        && kept.as_ref().is_none_or(|old| key(&next) >= key(old))
    {
        *kept = Some(next);
    }
}

/// Typed Gemini SSE chunk using `RawValue` for `functionCall.args` so arbitrary-precision
/// numbers (including 400-digit literals) never pass through `f64` and duplicate `functionCall`
/// keys on a single part fail closed instead of mixing members.
#[derive(Deserialize)]
struct GeminiChunk {
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    candidates: Option<Vec<GeminiCandidate>>,
    #[serde(default, rename = "promptFeedback")]
    prompt_feedback: Option<Value>,
    #[serde(default, rename = "usageMetadata")]
    usage_metadata: Option<Value>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    #[serde(default)]
    content: Option<GeminiContent>,
    #[serde(default, rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct GeminiContent {
    #[serde(default)]
    parts: Option<Vec<GeminiPart>>,
}

#[derive(Deserialize)]
struct GeminiPart {
    #[serde(default)]
    thought: Option<bool>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default, rename = "functionCall")]
    function_call: Option<GeminiFunctionCall>,
    #[serde(default, rename = "thoughtSignature", alias = "thought_signature")]
    thought_signature: Option<String>,
}

#[derive(Deserialize)]
struct GeminiFunctionCall {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    args: Option<Box<RawValue>>,
}

impl Dialect for Events {
    fn line(&mut self, line: &[u8]) -> Vec<Item> {
        let Ok(text) = std::str::from_utf8(line) else {
            return vec![Err(ProviderError::ambiguous("provider event is not UTF-8"))];
        };
        let Some(data) = text.trim().strip_prefix("data:") else {
            return Vec::new();
        };
        let chunk: GeminiChunk = match serde_json::from_str(data.trim()) {
            Ok(c) => c,
            Err(_) => return vec![Err(ProviderError::ambiguous("invalid provider event"))],
        };
        if chunk.error.as_ref().is_some_and(|e| !e.is_null()) {
            return vec![Err(ProviderError::ambiguous(
                "provider reported an error mid-stream",
            ))];
        }
        let mut out = Vec::new();
        if let Some(candidate) = chunk.candidates.as_deref().and_then(|cs| cs.first()) {
            self.candidate = true;
            if let Some(parts) = candidate.content.as_ref().and_then(|c| c.parts.as_deref()) {
                for p in parts {
                    if p.thought == Some(true) {
                        continue;
                    }
                    if let Some(t) = p.text.as_deref()
                        && !t.is_empty()
                    {
                        out.push(Ok(ProviderEvent::Delta(t.to_owned())));
                    }
                    if let Some(fc) = &p.function_call
                        && let Some(name) = fc.name.as_deref()
                        && !name.is_empty()
                    {
                        let idx = self.next_tool;
                        if idx >= super::tools::MAX_TOOLS {
                            return vec![Err(ProviderError::ambiguous(
                                "provider emitted too many tool calls",
                            ))];
                        }
                        self.next_tool = self.next_tool.saturating_add(1);
                        let id = fc
                            .id
                            .as_deref()
                            .filter(|s| super::tools::is_valid_tool_call_id(s))
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("{}_{idx}", self.call_prefix));
                        let thought_signature = p
                            .thought_signature
                            .as_deref()
                            .filter(|s| super::tools::is_valid_thought_signature(s))
                            .map(str::to_owned);
                        let arguments_delta = fc
                            .args
                            .as_deref()
                            .map(|r| r.get().to_owned())
                            .unwrap_or_else(|| "{}".to_owned());
                        out.push(Ok(ProviderEvent::ToolCallDelta(ToolCallDelta {
                            index: idx,
                            id: Some(id),
                            name: Some(name.to_owned()),
                            arguments_delta,
                            thought_signature,
                        })));
                    }
                }
            }
            if let Some(reason) = candidate.finish_reason.as_deref() {
                if !NORMAL_FINISH.contains(&reason) {
                    out.push(Err(ProviderError::ambiguous("provider finished with an error")));
                    return out;
                }
                self.finished = true;
                let mapped = if reason == "STOP" && self.next_tool > 0 {
                    "tool_calls"
                } else {
                    reason
                };
                out.extend(Native::finish(mapped).map(|n| Ok(ProviderEvent::Native(n))));
            }
        } else if let Some(reason) = chunk
            .prompt_feedback
            .as_ref()
            .and_then(|f| f["blockReason"].as_str())
            && PROMPT_BLOCK.contains(&reason)
        {
            self.block = Some(reason.to_owned());
        }
        if let Some(usage_meta) = &chunk.usage_metadata {
            let native = Native::counts(
                usage_meta,
                &[
                    "cachedContentTokenCount",
                    "thoughtsTokenCount",
                    "toolUsePromptTokenCount",
                ],
            );
            keep_larger(
                &mut self.usage,
                usage(usage_meta, self.finished).map(|usage| UsageSnapshot {
                    usage,
                    native: native.clone(),
                }),
            );
            if !self.candidate {
                keep_larger(
                    &mut self.block_usage,
                    usage(usage_meta, true).map(|usage| UsageSnapshot { usage, native }),
                );
            }
        }
        out
    }

    /// The body ended cleanly: a normal finish ends the stream with the winning usage.
    fn end(&mut self) -> Vec<Item> {
        let mut out: Vec<Item> = Vec::new();
        if !self.finished {
            let Some(reason) = self.block.take().filter(|_| !self.candidate) else {
                return out;
            };
            out.extend(Native::finish(&reason).map(|n| Ok(ProviderEvent::Native(n))));
            self.usage = self.block_usage.take();
        }
        if let Some(snap) = self.usage.take() {
            out.extend(snap.native.map(|n| Ok(ProviderEvent::Native(n))));
            out.push(Ok(snap.usage));
        }
        out.push(Ok(ProviderEvent::Done));
        out
    }
}

#[cfg(test)]
#[path = "gemini_tests.rs"]
mod tests;

//! Server-sent events mapped to provider events. The reader (`events_with`) splits lines and
//! enforces the size caps; a `Dialect` maps lines to events for one wire protocol. The OpenAI
//! dialect is here: each `data:` line holds one chunk, `choices[0].delta.content` becomes a delta
//! and `usage` (sent last when `stream_options.include_usage` is set) becomes usage. `[DONE]` ends
//! the stream. Other SSE fields and comments are ignored. Usage is never synthesized: a stream
//! that ends without it is recorded `unresolved` by the caller.

use std::collections::VecDeque;

use futures::StreamExt;
use serde_json::Value;

use super::{EventStream, Native, ProviderError, ProviderEvent, ToolCallDelta, body_error};

/// OpenAI usage details kept as native values.
const OPENAI_USAGE: &[&str] = &[
    "prompt_tokens_details.cached_tokens",
    "completion_tokens_details.reasoning_tokens",
];

pub type Item = Result<ProviderEvent, ProviderError>;

/// One wire protocol's event mapping. `line` sees every line (newline included); `end` runs once
/// when the body ends cleanly, for protocols whose stream has no end marker. Within one call,
/// events go in the order delta, usage, then `Done` or an error: the reader stops after either.
pub trait Dialect: Send + 'static {
    fn line(&mut self, line: &[u8]) -> Vec<Item>;
    fn end(&mut self) -> Vec<Item> {
        Vec::new()
    }
}

/// The JSON of a `data:` line; `None` for other SSE fields, comments and blank lines.
pub fn data(line: &[u8]) -> Option<Result<Value, ProviderError>> {
    let Ok(text) = std::str::from_utf8(line) else {
        return Some(Err(ProviderError::ambiguous("provider event is not UTF-8")));
    };
    let data = text.trim().strip_prefix("data:")?.trim();
    Some(serde_json::from_str(data).map_err(|_| ProviderError::ambiguous("invalid provider event")))
}

/// A non-negative token count. Some providers send counts as JSON doubles (`5.0`).
pub fn count(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.fract() == 0.0 && *f <= 1e15)
                .map(|f| f as i64)
        })
        .filter(|n| *n >= 0)
}

/// Finish reasons that end a choice normally, including TGI's legacy `eos_token` and
/// `stop_sequence`. Anything else (an `error` or `abort` some servers send) means the provider
/// failed after it accepted the request.
const NORMAL_FINISH: &[&str] = &[
    "stop",
    "length",
    "content_filter",
    "tool_calls",
    "function_call",
    "eos_token",
    "stop_sequence",
];

struct OpenAiDialect;

impl Dialect for OpenAiDialect {
    /// Events in one line, in order: delta, finish failure or native finish reason, native
    /// usage, usage, done.
    fn line(&mut self, line: &[u8]) -> Vec<Item> {
        let Ok(text) = std::str::from_utf8(line) else {
            return vec![Err(ProviderError::ambiguous("provider event is not UTF-8"))];
        };
        let Some(data) = text.trim().strip_prefix("data:") else {
            return Vec::new();
        };
        let data = data.trim();
        if data == "[DONE]" {
            return vec![Ok(ProviderEvent::Done)];
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return vec![Err(ProviderError::ambiguous("invalid provider event"))];
        };
        if !v["error"].is_null() || v["object"] == "error" {
            return vec![Err(ProviderError::ambiguous(
                "provider reported an error mid-stream",
            ))];
        }
        let mut out = Vec::new();
        let choice = &v["choices"][0];
        if let Some(text) = choice["delta"]["content"].as_str()
            && !text.is_empty()
        {
            out.push(Ok(ProviderEvent::Delta(text.to_owned())));
        }
        if let Some(tool_calls) = choice["delta"]["tool_calls"].as_array() {
            for tc in tool_calls {
                let Some(index) = tc["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|&i| i < super::tools::MAX_TOOLS)
                else {
                    return vec![Err(ProviderError::ambiguous(
                        "provider emitted tool call index out of bounds",
                    ))];
                };
                let id = tc["id"].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                let name = tc["function"]["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let arguments_delta = tc["function"]["arguments"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let thought_signature = match &tc["extra_content"]["google"]["thought_signature"] {
                    Value::Null => None,
                    Value::String(s) if s.is_empty() => None,
                    Value::String(s) if super::tools::is_valid_thought_signature(s) => Some(s.clone()),
                    _ => {
                        out.push(Ok(ProviderEvent::InvalidSignature(index)));
                        None
                    }
                };
                if id.is_some()
                    || name.is_some()
                    || !arguments_delta.is_empty()
                    || thought_signature.is_some()
                {
                    out.push(Ok(ProviderEvent::ToolCallDelta(ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                        thought_signature,
                    })));
                }
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            if !NORMAL_FINISH.contains(&reason) {
                out.push(Err(ProviderError::ambiguous("provider finished with an error")));
                return out;
            }
            out.extend(Native::finish(reason).map(|n| Ok(ProviderEvent::Native(n))));
        }
        let usage = &v["usage"];
        if !usage.is_null() {
            out.extend(Native::counts(usage, OPENAI_USAGE).map(|n| Ok(ProviderEvent::Native(n))));
            out.push(
                match (
                    usage["prompt_tokens"].as_i64(),
                    usage["completion_tokens"].as_i64(),
                ) {
                    (Some(input), Some(output)) if input >= 0 && output >= 0 => {
                        Ok(ProviderEvent::Usage { input, output })
                    }
                    _ => Err(ProviderError::ambiguous("provider usage without token counts")),
                },
            );
        }
        out
    }
}

/// Lines longer than this (newline excluded) are refused rather than buffered without bound or
/// passed to a dialect.
pub(super) const MAX_LINE: usize = 1 << 20;

/// Most bytes one stream may carry: 4 KiB per output token (a chunk carries at least one, plus
/// its JSON envelope) and 64 KiB for the opening and closing chunks, never more than 16 MiB.
pub fn stream_cap(max_tokens: u32) -> usize {
    (64usize << 10)
        .saturating_add((max_tokens as usize).saturating_mul(4 << 10))
        .min(16 << 20)
}

struct Reader<S, D> {
    bytes: S,
    buf: Vec<u8>,
    pending: VecDeque<Item>,
    finished: bool,
    ended: bool,
    /// Bytes still allowed; a stream past its cap is ambiguous (the request arrived).
    budget: usize,
    dialect: D,
}

/// The OpenAI-compatible event stream for a successful response.
pub fn events(resp: reqwest::Response, cap: usize) -> EventStream {
    events_with(resp, cap, OpenAiDialect)
}

/// The event stream for a successful response in `dialect`. Ends after `Done`, the first error,
/// the end of the body, or `cap` bytes.
pub fn events_with(resp: reqwest::Response, cap: usize, dialect: impl Dialect) -> EventStream {
    let reader = Reader {
        bytes: resp.bytes_stream(),
        buf: Vec::new(),
        pending: VecDeque::new(),
        finished: false,
        ended: false,
        budget: cap,
        dialect,
    };
    Box::pin(futures::stream::unfold(reader, |mut r| async move {
        loop {
            if r.finished {
                return None;
            }
            if let Some(item) = r.pending.pop_front() {
                r.finished = !matches!(
                    item,
                    Ok(ProviderEvent::Delta(_)
                        | ProviderEvent::ToolCallDelta(_)
                        | ProviderEvent::InvalidSignature(_)
                        | ProviderEvent::Usage { .. }
                        | ProviderEvent::Native(_))
                );
                return Some((item, r));
            }
            if let Some(pos) = r.buf.iter().position(|b| *b == b'\n') {
                // `pos` is the line's length without its newline. Check it here so the limit
                // holds however the transport split the bytes into chunks.
                if pos > MAX_LINE {
                    r.finished = true;
                    return Some((Err(ProviderError::ambiguous("provider event too large")), r));
                }
                let line: Vec<u8> = r.buf.drain(..=pos).collect();
                let items = r.dialect.line(&line);
                r.pending.extend(items);
                continue;
            }
            if r.buf.len() > MAX_LINE {
                r.finished = true;
                return Some((Err(ProviderError::ambiguous("provider event too large")), r));
            }
            if r.ended {
                return None;
            }
            match r.bytes.next().await {
                Some(Ok(chunk)) if chunk.len() > r.budget => {
                    r.finished = true;
                    return Some((Err(ProviderError::ambiguous("provider stream too large")), r));
                }
                Some(Ok(chunk)) => {
                    r.budget -= chunk.len();
                    r.buf.extend_from_slice(&chunk);
                }
                Some(Err(e)) => {
                    r.finished = true;
                    return Some((Err(body_error(&e)), r));
                }
                None => {
                    // A last line without a newline still counts.
                    r.ended = true;
                    let rest = std::mem::take(&mut r.buf);
                    let mut items = r.dialect.line(&rest);
                    if items.iter().all(Result::is_ok) {
                        items.extend(r.dialect.end());
                    }
                    r.pending.extend(items);
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(line: &str) -> Vec<ProviderEvent> {
        OpenAiDialect
            .line(line.as_bytes())
            .into_iter()
            .map(|r| r.expect("ok event"))
            .collect()
    }

    #[test]
    fn maps_deltas_usage_and_done() {
        assert_eq!(
            ok(r#"data: {"choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}]}"#),
            vec![ProviderEvent::Delta("Hi".into())]
        );
        assert_eq!(
            ok(
                r#"data: {"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7,"prompt_tokens_details":{"cached_tokens":4},"completion_tokens_details":{"reasoning_tokens":1}}}"#
            ),
            vec![
                Native::event(
                    None,
                    &[
                        ("completion_tokens_details.reasoning_tokens", 1),
                        ("prompt_tokens_details.cached_tokens", 4)
                    ]
                ),
                ProviderEvent::Usage { input: 5, output: 2 }
            ]
        );
        // Some servers put usage on the last content chunk.
        assert_eq!(
            ok(
                r#"data: {"choices":[{"delta":{"content":"."},"finish_reason":"length"}],"usage":{"prompt_tokens":1,"completion_tokens":3}}"#
            ),
            vec![
                ProviderEvent::Delta(".".into()),
                Native::event(Some("length"), &[]),
                ProviderEvent::Usage { input: 1, output: 3 }
            ]
        );
        assert_eq!(ok("data: [DONE]"), vec![ProviderEvent::Done]);
        for legacy in ["eos_token", "stop_sequence"] {
            let line = format!(r#"data: {{"choices":[{{"delta":{{}},"finish_reason":"{legacy}"}}]}}"#);
            assert_eq!(
                ok(&line),
                vec![Native::event(Some(legacy), &[])],
                "TGI {legacy} is a normal finish"
            );
        }
        assert!(ok(": keep-alive").is_empty());
        assert!(ok("event: message").is_empty());
        assert!(ok(r#"data: {"choices":[{"delta":{"role":"assistant"}}]}"#).is_empty());
        // Incremental tool_calls deltas and tool_calls finish reason.
        assert_eq!(
            ok(
                r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":"}}]},"finish_reason":null}]}"#
            ),
            vec![ProviderEvent::ToolCallDelta(ToolCallDelta {
                index: 0,
                id: Some("call_1".into()),
                name: Some("get_weather".into()),
                arguments_delta: "{\"city\":".into(),
                thought_signature: None,
            })]
        );
        assert_eq!(
            ok(
                r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"NYC\"}"}}]},"finish_reason":"tool_calls"}]}"#
            ),
            vec![
                ProviderEvent::ToolCallDelta(ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    arguments_delta: "\"NYC\"}".into(),
                    thought_signature: None,
                }),
                Native::event(Some("tool_calls"), &[]),
            ]
        );
        let bad_idx = OpenAiDialect.line(
            br#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":999,"id":"c","function":{"name":"f","arguments":"{}"}}]}}]}"#,
        );
        assert!(
            bad_idx.iter().any(Result::is_err),
            "index >= MAX_TOOLS must error"
        );
    }

    #[test]
    fn errors_and_bad_finishes_are_ambiguous() {
        for line in [
            r#"data: {"error":{"message":"overloaded"}}"#,
            r#"data: {"object":"error","message":"model failed","code":500}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"error"}]}"#,
            r#"data: {"choices":[],"usage":{"prompt_tokens":"x"}}"#,
            "data: {not json",
        ] {
            let out = OpenAiDialect.line(line.as_bytes());
            let err = out.iter().find_map(|r| r.as_ref().err()).expect("an error");
            assert!(!err.no_charge_proof, "{line}");
        }
    }

    #[tokio::test]
    async fn a_stream_past_its_cap_is_ambiguous() {
        use futures::StreamExt;
        let chunk = r#"data: {"choices":[{"delta":{"content":"word "}}]}"#;
        let body = format!("{chunk}\n\n").repeat(100);
        let resp = |b: String| reqwest::Response::from(axum::http::Response::new(b));
        let all: Vec<_> = events(resp(body.clone()), body.len()).collect().await;
        assert!(
            all.iter().all(Result::is_ok),
            "a stream within its cap is read whole"
        );
        let capped: Vec<_> = events(resp(body), 1024).collect().await;
        let err = capped
            .last()
            .and_then(|r| r.as_ref().err())
            .expect("over the cap fails");
        assert!(!err.no_charge_proof, "too large is ambiguous, never not_sent");
        assert!(stream_cap(u32::MAX) == 16 << 20 && stream_cap(16) > 64 << 10);

        // The per-line limit holds for every chunk layout: a line of exactly MAX_LINE bytes is
        // read, one byte more is refused before the dialect sees it, and earlier events keep
        // their order.
        let line = |len: usize| {
            let envelope = r#"data: {"choices":[{"delta":{"content":""}}]}"#.len();
            let text = "a".repeat(len - envelope);
            (
                format!(r#"data: {{"choices":[{{"delta":{{"content":"{text}"}}}}]}}"#),
                text,
            )
        };
        let first = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n";
        let done = "data: [DONE]\n";
        type Layout = fn(&str, &str, &str) -> Vec<String>;
        let layouts: [(&str, Layout); 3] = [
            ("one chunk", |a, big, b| vec![format!("{a}{big}\n{b}")]),
            ("line split across chunks", |a, big, b| {
                let (head, tail) = big.split_at(big.len() / 2);
                vec![format!("{a}{head}"), format!("{tail}\n{b}")]
            }),
            ("newline in the next chunk", |a, big, b| {
                vec![format!("{a}{big}"), format!("\n{b}")]
            }),
        ];
        for (name, layout) in layouts {
            for len in [MAX_LINE, MAX_LINE + 1] {
                let (big, text) = line(len);
                assert_eq!(big.len(), len);
                let chunks = layout(first, &big, done);
                let cap: usize = chunks.iter().map(String::len).sum();
                let body = reqwest::Body::wrap_stream(futures::stream::iter(
                    chunks.into_iter().map(Ok::<_, std::io::Error>),
                ));
                let resp = reqwest::Response::from(axum::http::Response::new(body));
                let out: Vec<_> = events(resp, cap).collect().await;
                assert_eq!(
                    out.first().and_then(|r| r.as_ref().ok()),
                    Some(&ProviderEvent::Delta("hi".into())),
                    "{name}, {len}"
                );
                if len == MAX_LINE {
                    let rest: Vec<_> = out[1..].iter().map(|r| r.as_ref().ok()).collect();
                    assert_eq!(
                        rest,
                        [Some(&ProviderEvent::Delta(text)), Some(&ProviderEvent::Done)],
                        "{name}: a line at the limit is read"
                    );
                } else {
                    assert_eq!(out.len(), 2, "{name}: nothing follows the refusal");
                    let err = out[1].as_ref().expect_err("an over-limit line fails");
                    assert!(!err.no_charge_proof, "{name}: too large is ambiguous");
                }
            }
        }
    }
}

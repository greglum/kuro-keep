//! Provider-native values kept beside the normalized ones: the provider's own finish reason and
//! selected usage counts (cached, reasoning or thinking tokens). Each adapter reads them from a
//! fixed list of fields, so nothing but a short token and integers ever leaves: never model
//! text, never error bodies, never the provider's usage object as sent.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::sse;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Native {
    /// The provider's finish or stop reason, kept only when it is 1-64 ASCII letters, digits or
    /// `_` (a self-hosted endpoint is untrusted).
    pub finish_reason: Option<String>,
    /// Provider usage counts by the provider's own field path (`prompt_tokens_details.cached_tokens`).
    pub usage: BTreeMap<&'static str, i64>,
}

impl Native {
    /// A finish reason alone; `None` when the string is not a plain token.
    pub fn finish(reason: &str) -> Option<Self> {
        let plain = (1..=64).contains(&reason.len())
            && reason.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        plain.then(|| Self {
            finish_reason: Some(reason.to_owned()),
            usage: BTreeMap::new(),
        })
    }

    /// The counts at `paths` (dot-separated, relative to `usage`) that are present and
    /// non-negative integers; `None` when there are none.
    pub fn counts(usage: &Value, paths: &[&'static str]) -> Option<Self> {
        let mut out = BTreeMap::new();
        for path in paths {
            let v = path.split('.').fold(usage, |v, k| &v[k]);
            if let Some(n) = sse::count(v) {
                out.insert(*path, n);
            }
        }
        (!out.is_empty()).then_some(Self {
            finish_reason: None,
            usage: out,
        })
    }

    /// Later values win: providers repeat cumulative counts.
    pub fn merge(&mut self, other: Native) {
        if other.finish_reason.is_some() {
            self.finish_reason = other.finish_reason;
        }
        self.usage.extend(other.usage);
    }

    /// `{finish_reason?, usage?}`, or `None` when nothing is known.
    pub fn to_json(&self) -> Option<Value> {
        let mut v = json!({});
        if let Some(r) = &self.finish_reason {
            v["finish_reason"] = json!(r);
        }
        if !self.usage.is_empty() {
            v["usage"] = json!(self.usage);
        }
        (v != json!({})).then_some(v)
    }

    /// The normalized finish reason for the native one: `stop`, `length`, `content_filter`,
    /// `tool_use` or `other`. `None` when no reason was seen.
    pub fn normalized(&self) -> Option<&'static str> {
        self.finish_reason.as_deref().map(normalize)
    }
}

#[cfg(test)]
impl Native {
    /// A native event for adapter tests.
    pub fn event(reason: Option<&str>, usage: &[(&'static str, i64)]) -> super::ProviderEvent {
        super::ProviderEvent::Native(Self {
            finish_reason: reason.map(str::to_owned),
            usage: usage.iter().copied().collect(),
        })
    }
}

/// One vocabulary over every protocol's finish reasons.
pub fn normalize(reason: &str) -> &'static str {
    match reason {
        "stop" | "end_turn" | "stop_sequence" | "STOP" | "COMPLETE" | "STOP_SEQUENCE" | "eos_token" => "stop",
        "length" | "max_tokens" | "MAX_TOKENS" | "model_context_window_exceeded" => "length",
        "content_filter"
        | "refusal"
        | "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "IMAGE_SAFETY"
        | "LANGUAGE"
        | "guardrail_intervened"
        | "content_filtered" => "content_filter",
        "tool_calls" | "function_call" | "tool_use" | "TOOL_CALL" => "tool_use",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_plain_reasons_and_listed_counts_only() {
        assert!(Native::finish("end_turn").is_some());
        for bad in ["", "stop now", "<b>", &"x".repeat(65), "stop\n"] {
            assert!(Native::finish(bad).is_none(), "{bad:?}");
        }
        let usage = json!({ "prompt_tokens_details": { "cached_tokens": 3 }, "secret": 9, "x": { "y": -1 } });
        let n =
            Native::counts(&usage, &["prompt_tokens_details.cached_tokens", "x.y", "missing"]).expect("one");
        assert_eq!(n.usage.len(), 1);
        assert_eq!(
            n.to_json(),
            Some(json!({ "usage": { "prompt_tokens_details.cached_tokens": 3 } }))
        );
        assert_eq!(Native::default().to_json(), None);
        assert_eq!(normalize("MAX_TOKENS"), "length");
        assert_eq!(normalize("something_new"), "other");
    }
}

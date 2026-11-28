//! Provider-native values kept beside the normalized ones: the provider's own finish reason and
//! selected usage counts (cached, reasoning or thinking tokens). Each adapter reads them from a
//! fixed list of fields, so nothing but a short token and integers ever leaves: never model
//! text, never error bodies, never the provider's usage object as sent.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::sse;

/// Specialized token counts that are subsets of the normalized `ProviderEvent::Usage` totals.
/// `Some(0)` preserves an upstream-reported zero; `None` means the provider omitted the field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenBreakdown {
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub reasoning: Option<i64>,
}

impl TokenBreakdown {
    /// Clamp each reported subset to `[0, parent_total]` (preferring `cache_write` before
    /// `cache_read` within `input`, matching settlement billing) while preserving presence.
    pub fn clamp_to_totals(self, input: i64, output: i64) -> Self {
        let input = input.max(0);
        let output = output.max(0);
        let cache_write = self.cache_write.map(|n| n.max(0).min(input));
        let cw = cache_write.unwrap_or(0);
        let cache_read = self.cache_read.map(|n| n.max(0).min(input - cw));
        let reasoning = self.reasoning.map(|n| n.max(0).min(output));
        Self {
            cache_read,
            cache_write,
            reasoning,
        }
    }
}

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

    /// Cache-read, cache-write, and reasoning token subsets reported across supported providers.
    /// Cohere's `cached_tokens` is excluded because Cohere's `billed_units.input_tokens` already
    /// reflects Cohere's post-cache billing.
    pub fn token_breakdown(&self) -> TokenBreakdown {
        let max_of = |keys: &[&str]| -> Option<i64> {
            keys.iter()
                .filter_map(|k| self.usage.get(k).copied())
                .map(|n| n.max(0))
                .max()
        };
        TokenBreakdown {
            cache_read: max_of(&[
                "prompt_tokens_details.cached_tokens",
                "cache_read_input_tokens",
                "cachedContentTokenCount",
                "cacheReadInputTokens",
            ]),
            cache_write: max_of(&["cache_creation_input_tokens", "cacheWriteInputTokens"]),
            reasoning: max_of(&[
                "completion_tokens_details.reasoning_tokens",
                "output_tokens_details.thinking_tokens",
                "thoughtsTokenCount",
            ]),
        }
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

    #[test]
    fn extracts_provider_cache_and_reasoning_breakdowns_without_cohere_double_discount() {
        let openai = Native::counts(
            &json!({
                "prompt_tokens_details": { "cached_tokens": 120 },
                "completion_tokens_details": { "reasoning_tokens": 45 },
            }),
            &[
                "prompt_tokens_details.cached_tokens",
                "completion_tokens_details.reasoning_tokens",
            ],
        )
        .expect("openai");
        assert_eq!(
            openai.token_breakdown(),
            TokenBreakdown {
                cache_read: Some(120),
                cache_write: None,
                reasoning: Some(45),
            }
        );

        let openai_zero = Native::counts(
            &json!({
                "prompt_tokens_details": { "cached_tokens": 0 },
                "completion_tokens_details": { "reasoning_tokens": 0 },
            }),
            &[
                "prompt_tokens_details.cached_tokens",
                "completion_tokens_details.reasoning_tokens",
            ],
        )
        .expect("openai zero");
        assert_eq!(
            openai_zero.token_breakdown(),
            TokenBreakdown {
                cache_read: Some(0),
                cache_write: None,
                reasoning: Some(0),
            }
        );

        let anthropic = Native::counts(
            &json!({
                "cache_creation_input_tokens": 300,
                "cache_read_input_tokens": 500,
                "output_tokens_details": { "thinking_tokens": 80 },
            }),
            &[
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens_details.thinking_tokens",
            ],
        )
        .expect("anthropic");
        assert_eq!(
            anthropic.token_breakdown(),
            TokenBreakdown {
                cache_read: Some(500),
                cache_write: Some(300),
                reasoning: Some(80),
            }
        );

        let cohere = Native::counts(&json!({ "cached_tokens": 250 }), &["cached_tokens"]).expect("cohere");
        assert_eq!(cohere.token_breakdown(), TokenBreakdown::default());
    }
}

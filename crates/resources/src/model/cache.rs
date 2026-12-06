//! Anthropic prompt-cache breakpoints (`cache_control`) carried from `POST /v1/messages` to the
//! adapters that can send them: Anthropic Messages (`cache_control` on the marked block), and
//! Bedrock `ConverseStream` for Anthropic models (a `cachePoint` block after it). Every other
//! adapter ignores them, since a breakpoint changes what a call costs, not what it answers.
//!
//! A breakpoint names a normalized unit, never a text position, so guardrail redaction cannot
//! move it: a tool by index, a message by index (the adapter marks the last block it sends for
//! that message), and a system block by the byte offset where it ends. The gateway computes
//! system offsets after redaction, from the redacted system segments.
//!
//! Breakpoints go only to a target whose resource pricing sets `cache_write_micros_per_mtok`.
//! Without that rate, cache writes would bill at the plain input rate while Anthropic charges
//! more, so such a target gets the request exactly as if it had no breakpoints.
//!
//! Marks never change the system text. Every target gets the text joined as before breakpoints
//! existed (the app prompt, a blank line, then the request's blocks joined by newlines), and
//! guardrails scan that same text with the same separators.
//!
//! Every breakpoint is sent as `{"type": "ephemeral"}`, the 5 minute cache. Pricing has one
//! cache-write rate, and Anthropic bills 1 hour writes higher, so a `ttl` of `"1h"` is sent as
//! the default 5 minute cache.

use serde::Serialize;
use serde_json::{Value, json};

use crate::config::Pricing;

/// Anthropic's limit on breakpoints in one request.
pub const MAX_BREAKPOINTS: usize = 4;

/// The separator between two system segments when the caller names none: a blank line.
pub const DEFAULT_SYSTEM_SEPARATOR: &str = "\n\n";

/// The Anthropic Messages wire value for every breakpoint.
pub fn control_json() -> Value {
    json!({ "type": "ephemeral" })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CacheBreakpoints {
    /// Byte offsets in `GenerateRequest::system` where a cached system block ends, ascending.
    pub system: Vec<usize>,
    /// Indexes into `GenerateRequest::tools`.
    pub tools: Vec<usize>,
    /// Indexes into `GenerateRequest::messages`.
    pub messages: Vec<usize>,
}

impl CacheBreakpoints {
    pub fn is_empty(&self) -> bool {
        self.system.is_empty() && self.tools.is_empty() && self.messages.is_empty()
    }

    pub fn tool(&self, index: usize) -> bool {
        self.tools.contains(&index)
    }

    pub fn message(&self, index: usize) -> bool {
        self.messages.contains(&index)
    }

    /// `system` cut into contiguous pieces, each ending at a system mark (`true`), then the rest
    /// (`false`). The pieces join back to `system` exactly. A mark that is out of order, past the
    /// end, or not on a character boundary is skipped; the gateway never makes one.
    pub fn system_blocks<'a>(&self, system: &'a str) -> Vec<(&'a str, bool)> {
        let mut out = Vec::with_capacity(self.system.len() + 1);
        let mut start = 0;
        for &at in &self.system {
            if at <= start || !system.is_char_boundary(at) {
                continue;
            }
            out.push((&system[start..at], true));
            start = at;
        }
        if start < system.len() || out.is_empty() {
            out.push((&system[start..], false));
        }
        out
    }
}

/// Whether a target with this pricing may receive breakpoints: only when a cache-write rate is
/// set, so cache writes never bill at the cheaper plain input rate.
pub fn forwards_breakpoints(pricing: Option<&Pricing>) -> bool {
    pricing.is_some_and(|p| p.cache_write_micros_per_mtok.is_some())
}

/// The separator after system segment `i`: `separators[i]`, or a blank line when unset.
pub fn system_separator(separators: &[&'static str], i: usize) -> &'static str {
    separators.get(i).copied().unwrap_or(DEFAULT_SYSTEM_SEPARATOR)
}

/// Join system segments with their separators, the one text every target receives and
/// guardrails scan, and turn marked segment indexes into the byte offsets where those segments
/// end in it.
pub fn join_system_segments(
    segments: &[String],
    separators: &[&'static str],
    marked: &[usize],
) -> (String, Vec<usize>) {
    let mut joined = String::new();
    let mut out = Vec::with_capacity(marked.len());
    for (i, seg) in segments.iter().enumerate() {
        if i > 0 {
            joined.push_str(system_separator(separators, i - 1));
        }
        joined.push_str(seg);
        if marked.contains(&i) {
            out.push(joined.len());
        }
    }
    (joined, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_segments_keep_marks_on_their_segment_ends() {
        // Redaction grew the first segment; the mark still ends exactly at that segment.
        let segs = [
            "SSN [REDACTED:SSN]".to_owned(),
            "tail é".to_owned(),
            "rest".to_owned(),
        ];
        let (joined, offsets) = join_system_segments(&segs, &["\n\n", "\n"], &[0, 1]);
        assert_eq!(joined, "SSN [REDACTED:SSN]\n\ntail é\nrest");
        let cache = CacheBreakpoints {
            system: offsets,
            ..Default::default()
        };
        let blocks = cache.system_blocks(&joined);
        assert_eq!(
            blocks,
            vec![
                ("SSN [REDACTED:SSN]", true),
                ("\n\ntail é", true),
                ("\nrest", false)
            ]
        );
        assert_eq!(blocks.iter().map(|b| b.0).collect::<String>(), joined);
    }
}

//! Anthropic prompt-cache breakpoints (`cache_control`) carried from `POST /v1/messages` to the
//! adapters that can send them: Anthropic Messages (`cache_control` on the marked block), and
//! Bedrock `ConverseStream` for Anthropic models (a `cachePoint` block after it). Every other
//! adapter ignores them, since a breakpoint changes what a call costs, not what it answers.
//!
//! A tool or message breakpoint names a normalized unit by index, so guardrail redaction cannot
//! move it; the adapter marks the last block it sends for that message. A system breakpoint is
//! the byte offset where a marked system block ends in the joined system text.
//!
//! Marks never change guardrail input or outcome. Guardrails scan the joined system text once,
//! exactly as without breakpoints, and then `keep_system_marks` moves each system offset into
//! the redacted text, or drops it when a redaction makes its place unclear.
//!
//! Breakpoints go only to a target whose resource pricing sets `cache_write_micros_per_mtok`.
//! Without that rate, cache writes would bill at the plain input rate while Anthropic charges
//! more, so such a target gets the request exactly as if it had no breakpoints.
//!
//! Every breakpoint is sent as `{"type": "ephemeral"}`, the 5 minute cache. Pricing has one
//! cache-write rate, and Anthropic bills 1 hour writes higher, so a `ttl` of `"1h"` is sent as
//! the default 5 minute cache.

use serde::Serialize;
use serde_json::{Value, json};

use crate::config::Pricing;

/// Anthropic's limit on breakpoints in one request.
pub const MAX_BREAKPOINTS: usize = 4;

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

/// System marks (byte offsets in `before`) moved into `after`, the text guardrails returned.
/// A mark stays where the text before it is unchanged, and shifts by the length change where
/// the text after it is unchanged. A mark at the end stays at the end. Any other mark, or one
/// both rules place differently, is dropped: a redaction overlaps it or makes its place
/// unclear. A mark between two separate redactions is dropped too; that costs a cache hit,
/// never correctness, since marks only split the text every target receives anyway.
pub fn keep_system_marks(before: &str, after: &str, marks: &[usize]) -> Vec<usize> {
    if before == after {
        return marks.to_vec();
    }
    let (b, a) = (before.as_bytes(), after.as_bytes());
    let prefix = b.iter().zip(a).take_while(|(x, y)| x == y).count();
    let suffix = b
        .iter()
        .rev()
        .zip(a.iter().rev())
        .take(b.len().min(a.len()) - prefix)
        .take_while(|(x, y)| x == y)
        .count();
    marks
        .iter()
        .filter_map(|&at| {
            if at == b.len() {
                return Some(a.len());
            }
            let kept = (at <= prefix).then_some(at);
            // `at + a.len() >= b.len()` here, since `at >= b.len() - suffix` and `suffix <= a.len()`.
            let shifted = (at >= b.len() - suffix).then(|| at + a.len() - b.len());
            match (kept, shifted) {
                (Some(k), Some(s)) if k != s => None,
                (k, s) => k.or(s),
            }
        })
        .filter(|&at| at > 0 && after.is_char_boundary(at))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_marks_follow_unchanged_text_and_drop_inside_redactions() {
        // Unchanged text keeps every mark.
        assert_eq!(keep_system_marks("alpha\nbeta", "alpha\nbeta", &[5]), vec![5]);
        // A redaction after the mark keeps it; one before shifts it; the end stays the end.
        let before = "alpha\nbeta é\ngamma";
        let after = "alpha\n[REDACTED] é\ngamma";
        assert_eq!(
            keep_system_marks(before, after, &[5, 13, before.len()]),
            vec![5, 19, after.len()]
        );
        assert_eq!(&after[..19], "alpha\n[REDACTED] é");
        let before = "SSN 123\nrest";
        let after = "SSN [REDACTED:SSN]\nrest";
        assert_eq!(keep_system_marks(before, after, &[7]), vec![18]);
        // A redaction across the mark drops it, as does text inserted exactly at it.
        assert!(keep_system_marks("alpha\nbeta", "masked", &[5]).is_empty());
        assert!(keep_system_marks("ab", "aXb", &[1]).is_empty());
        // A mark between two separate redactions is dropped.
        assert!(keep_system_marks("x1 mid x2", "R mid R", &[6]).is_empty());

        let cache = CacheBreakpoints {
            system: vec![19],
            ..Default::default()
        };
        let after = "alpha\n[REDACTED] é\ngamma";
        assert_eq!(
            cache.system_blocks(after),
            vec![("alpha\n[REDACTED] é", true), ("\ngamma", false)]
        );
    }
}

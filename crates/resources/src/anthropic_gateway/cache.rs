//! `cache_control` breakpoints on `POST /v1/messages`: value checks, Anthropic's per-request
//! limit, and where each breakpoint lands in the normalized request (`model::cache`).
//!
//! Text and `tool_use` blocks of one message merge into one normalized message, so a breakpoint
//! on any of them lands on the end of that message. A breakpoint on a `tool_result` block, or on
//! the last block of its `content`, lands on that tool result. A system breakpoint ends a system
//! segment. Two breakpoints that land on the same place count once.

use kernel::{ApiError, ApiResult};
use serde_json::Value;

use crate::model::cache::{CacheBreakpoints, MAX_BREAKPOINTS};

/// Check one optional `cache_control` value: `{"type": "ephemeral"}` with an optional `ttl` of
/// `"5m"` or `"1h"`. `null` means none, as in Anthropic's API. `pointer` names the field for
/// errors.
pub(super) fn parse(raw: Option<&Value>, pointer: impl FnOnce() -> String) -> ApiResult<bool> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(false);
    };
    let ok = raw.as_object().is_some_and(|o| {
        o.get("type").and_then(Value::as_str) == Some("ephemeral")
            && o.keys().all(|k| k == "type" || k == "ttl")
            && o.get("ttl")
                .is_none_or(|t| matches!(t.as_str(), Some("5m" | "1h")))
    });
    if ok {
        Ok(true)
    } else {
        Err(ApiError::validation(
            "cache_control must be {\"type\": \"ephemeral\"} with an optional ttl of \"5m\" or \"1h\".",
        )
        .field(pointer()))
    }
}

/// Breakpoints in normalized units. System entries are segment indexes until the gateway turns
/// them into byte offsets after guardrails ran.
#[derive(Default)]
pub(super) struct Plan {
    pub system: Vec<usize>,
    pub cache: CacheBreakpoints,
}

impl Plan {
    fn count(&self) -> usize {
        self.system.len() + self.cache.tools.len() + self.cache.messages.len()
    }

    fn add(list: &mut Vec<usize>, at: usize, count: usize, pointer: &str) -> ApiResult<()> {
        if list.contains(&at) {
            return Ok(());
        }
        if count >= MAX_BREAKPOINTS {
            return Err(
                ApiError::validation("A request may set at most 4 cache_control breakpoints.")
                    .field(pointer.to_owned()),
            );
        }
        list.push(at);
        Ok(())
    }

    pub fn tool(&mut self, index: usize, pointer: &str) -> ApiResult<()> {
        let n = self.count();
        Self::add(&mut self.cache.tools, index, n, pointer)
    }

    pub fn system_segment(&mut self, index: usize, pointer: &str) -> ApiResult<()> {
        let n = self.count();
        Self::add(&mut self.system, index, n, pointer)
    }

    pub fn message(&mut self, index: usize, pointer: &str) -> ApiResult<()> {
        let n = self.count();
        Self::add(&mut self.cache.messages, index, n, pointer)
    }
}

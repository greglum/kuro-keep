//! `cache_control` breakpoints on `POST /v1/messages`: value checks, Anthropic's per-request
//! limit, and where each breakpoint lands in the normalized request (`model::cache`).
//!
//! Text and `tool_use` blocks of one message merge into one normalized message, so a breakpoint
//! on any of them lands on the end of that message. A breakpoint on a `tool_result` block, or on
//! the last block of its `content`, lands on that tool result. A system breakpoint is the byte
//! offset where its block ends in the joined system text. Two breakpoints that land on the same
//! place count once.

use kernel::{ApiError, ApiResult};
use serde_json::Value;

use crate::model::cache::{CacheBreakpoints, MAX_BREAKPOINTS};

/// Whether one optional `cache_control` value sets a breakpoint: an object whose `type` is
/// `"ephemeral"`. Anything else (null, another type, an unknown shape) sets none, as before
/// breakpoints were forwarded, so a client that sends a newer form is never refused. Other
/// keys, including `ttl`, are not forwarded (see `model::cache`).
pub(super) fn parse(raw: Option<&Value>) -> bool {
    raw.and_then(|v| v.get("type")).and_then(Value::as_str) == Some("ephemeral")
}

/// Breakpoints in normalized units. System entries are byte offsets in the unredacted system
/// text; the gateway moves them into the redacted text after guardrails ran.
#[derive(Default)]
pub(super) struct Plan {
    pub cache: CacheBreakpoints,
}

impl Plan {
    fn count(&self) -> usize {
        self.cache.system.len() + self.cache.tools.len() + self.cache.messages.len()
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

    pub fn system(&mut self, offset: usize, pointer: &str) -> ApiResult<()> {
        let n = self.count();
        Self::add(&mut self.cache.system, offset, n, pointer)
    }

    pub fn message(&mut self, index: usize, pointer: &str) -> ApiResult<()> {
        let n = self.count();
        Self::add(&mut self.cache.messages, index, n, pointer)
    }
}

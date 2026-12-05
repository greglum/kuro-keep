//! What a caller gets back from an upstream `tools/call` (`upstream_call`). The result must be a
//! well-formed `CallToolResult`: an object whose `content` is an array of objects and whose
//! `isError`, if present, is a boolean; anything else is a failed upstream call, never `ok`. Only
//! text content passes, and output guardrails check the whole result before it is shown.

use kernel::{api_key::ApiKeyAuth, context::RequestCtx};
use serde_json::{Value, json};

use super::tools::{RpcErr, api_err_to_tool_or_rpc, tool_result};
use crate::{
    guardrails::{
        engine::EvalStage,
        runtime::{evaluate_output_parts_with_policies, load_policies},
    },
    model::ToolCall,
    state::State,
};

/// A refusal shown to the caller as a failed tool result with a fixed code.
pub(super) fn tool_error(code: &str, message: &str) -> Value {
    tool_result(
        message.to_owned(),
        json!({ "error": { "code": code, "message": message } }),
        true,
    )
}

pub(super) fn upstream_failed(reason: &str) -> Value {
    let msg = format!("The upstream tool call failed ({reason}).");
    tool_error("upstream_failed", &msg)
}

/// The content blocks and the error flag of a well-formed result, or `None`.
fn envelope(result: &Value) -> Option<(&Vec<Value>, bool)> {
    let result = result.as_object()?;
    let content = result.get("content")?.as_array()?;
    if !content.iter().all(Value::is_object) {
        return None;
    }
    let is_error = match result.get("isError") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    Some((content, is_error))
}

/// Keep text content only, run output guardrails over the whole result, and answer the outcome
/// to record with what the caller gets.
pub(super) async fn guard_output(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    result: Value,
) -> (&'static str, Result<Value, RpcErr>) {
    let Some((content, is_error)) = envelope(&result) else {
        return ("upstream_failed", Ok(upstream_failed("malformed")));
    };
    let text_only = content
        .iter()
        .all(|c| c["type"] == "text" && c["text"].is_string() && c.as_object().is_some_and(|o| o.len() == 2));
    let structured = &result["structuredContent"];
    if !text_only || !(structured.is_null() || structured.is_object()) {
        let msg = "The upstream answered content other than text, which is not passed on.";
        return ("unsupported_content", Ok(tool_error("unsupported_content", msg)));
    }
    let mut kept = json!({ "content": content });
    if structured.is_object() {
        kept["structuredContent"] = structured.clone();
    }
    let db = &state.kernel.db;
    let policies = match load_policies(db, Some(&key.app_id), EvalStage::Output).await {
        Ok(p) => p,
        Err(e) => return ("unavailable", api_err_to_tool_or_rpc(e)),
    };
    let wrapped = [ToolCall {
        id: String::new(),
        name: String::new(),
        arguments: kept.to_string(),
        thought_signature: None,
    }];
    let checked = evaluate_output_parts_with_policies(
        db,
        &state.metrics,
        ctx.id,
        &key.app_id,
        key.principal.id,
        Some(key.id),
        &policies,
        "",
        &wrapped,
        None,
    )
    .await;
    let safe = match checked {
        // A result the guardrails rewrote into something unreadable is not passed on.
        Ok(Ok((_, calls))) => match calls.first().map(|c| serde_json::from_str::<Value>(&c.arguments)) {
            Some(Ok(v)) => v,
            _ => {
                return (
                    "content_filter",
                    Ok(tool_error("content_filter", "Blocked by guardrail policy.")),
                );
            }
        },
        Ok(Err(msg)) => return ("content_filter", Ok(tool_error("content_filter", &msg))),
        Err(e) => return ("unavailable", api_err_to_tool_or_rpc(e)),
    };
    let mut out = safe;
    out["isError"] = json!(is_error);
    (if is_error { "tool_error" } else { "ok" }, Ok(out))
}

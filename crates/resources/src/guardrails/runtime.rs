//! Runtime input/output guardrail evaluation for text, tools, schemas, and discrete segments.

use kernel::ApiResult;
use sqlx::PgPool;
use uuid::Uuid;

pub(super) use super::hits::aggregate_hits;
pub(crate) use super::hits::{HitContext, load_policies, record_hits_and_enforce_locks};
use super::{
    engine::{EvalStage, MAX_EVAL_BYTES, PolicySpec, RuleHit, evaluate_text_bounded},
    tool_json::{evaluate_immutable_text, evaluate_tool_arguments, evaluate_tool_definitions},
};
use crate::{
    model::{Message, ToolDefinition},
    process_metrics::ProcessMetrics,
    state::State,
};

/// Check active lockouts and evaluate input policies on discrete `system_segments` (when non-empty)
/// or combined `system`, `messages`, `tools`, and `response_format` under one shared budget.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_input_with_segments(
    state: &State,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    system: &mut Option<String>,
    system_segments: &mut [String],
    messages: &mut [Message],
    tools: &mut [ToolDefinition],
    response_format: Option<&mut crate::model::ResponseFormat>,
) -> ApiResult<()> {
    let db = &state.kernel.db;
    let pending = super::prepared::prepare_input_with_format(
        db,
        &state.metrics,
        request_id,
        app_id,
        principal_id,
        api_key_id,
        system,
        system_segments,
        messages,
        tools,
        response_format,
    )
    .await?;
    pending
        .record(db, &state.metrics, request_id, app_id, principal_id, api_key_id)
        .await
}

struct ScanState {
    remaining: usize,
    hits: Vec<RuleHit>,
    blocked: Option<String>,
}

impl ScanState {
    fn new(max_bytes: usize) -> Self {
        Self {
            remaining: max_bytes,
            hits: Vec::new(),
            blocked: None,
        }
    }

    fn eval_text(&mut self, policies: &[PolicySpec], stage: EvalStage, slot: &mut String) {
        let orig_len = slot.len();
        let out = evaluate_text_bounded(policies, stage, slot, self.remaining);
        self.remaining = self.remaining.saturating_sub(orig_len.max(out.text.len()));
        *slot = out.text;
        self.hits.extend(out.hits);
        if out.blocked {
            self.blocked = out.block_message;
        }
    }
}

pub(super) fn evaluate_input_parts(
    policies: &[PolicySpec],
    system: &mut Option<String>,
    system_segments: &mut [String],
    messages: &mut [Message],
    tools: &mut [ToolDefinition],
    response_format: Option<&mut crate::model::ResponseFormat>,
    max_bytes: usize,
) -> (Vec<RuleHit>, Option<String>) {
    let mut s = ScanState::new(max_bytes);

    if !system_segments.is_empty() {
        for seg in system_segments.iter_mut() {
            s.eval_text(policies, EvalStage::Input, seg);
            if s.blocked.is_some() {
                break;
            }
        }
    } else if let Some(sys) = system.as_mut() {
        s.eval_text(policies, EvalStage::Input, sys);
    }

    if s.blocked.is_none() && !tools.is_empty() {
        evaluate_tool_definitions(policies, tools, &mut s.remaining, &mut s.hits, &mut s.blocked);
    }

    if s.blocked.is_none()
        && let Some(crate::model::ResponseFormat::JsonSchema(rs)) = response_format
    {
        evaluate_immutable_text(
            policies,
            EvalStage::Input,
            &rs.name,
            &mut s.remaining,
            &mut s.hits,
            &mut s.blocked,
            "response_format schema name violated a guardrail policy.",
        );
        if s.blocked.is_none()
            && let Some(desc) = rs.description.as_mut()
        {
            s.eval_text(policies, EvalStage::Input, desc);
        }
        if s.blocked.is_none() {
            crate::guardrails::tool_json::evaluate_json_value(
                policies,
                EvalStage::Input,
                &mut rs.schema,
                false,
                &mut s.remaining,
                &mut s.hits,
                &mut s.blocked,
            );
        }
    }

    if s.blocked.is_none() {
        'msgs: for msg in messages.iter_mut() {
            s.eval_text(policies, EvalStage::Input, &mut msg.content);
            if s.blocked.is_some() {
                break 'msgs;
            }
            if let Some(call_id) = msg.tool_call_id.as_deref() {
                evaluate_immutable_text(
                    policies,
                    EvalStage::Input,
                    call_id,
                    &mut s.remaining,
                    &mut s.hits,
                    &mut s.blocked,
                    "Tool call id violated a guardrail policy.",
                );
                if s.blocked.is_some() {
                    break 'msgs;
                }
            }
            for tc in &mut msg.tool_calls {
                evaluate_immutable_text(
                    policies,
                    EvalStage::Input,
                    &tc.id,
                    &mut s.remaining,
                    &mut s.hits,
                    &mut s.blocked,
                    "Tool call id violated a guardrail policy.",
                );
                if s.blocked.is_some() {
                    break 'msgs;
                }
                evaluate_immutable_text(
                    policies,
                    EvalStage::Input,
                    &tc.name,
                    &mut s.remaining,
                    &mut s.hits,
                    &mut s.blocked,
                    "Tool call name violated a guardrail policy.",
                );
                if s.blocked.is_some() {
                    break 'msgs;
                }
                tc.arguments = evaluate_tool_arguments(
                    policies,
                    EvalStage::Input,
                    &tc.arguments,
                    &mut s.remaining,
                    &mut s.hits,
                    &mut s.blocked,
                );
                if s.blocked.is_some() {
                    break 'msgs;
                }
            }
        }
    }

    (s.hits, s.blocked)
}

/// Check active lockouts and evaluate input policies on `system`, `messages`, and `tools` in place.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_input(
    state: &State,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    system: &mut Option<String>,
    messages: &mut [Message],
    tools: &mut [ToolDefinition],
) -> ApiResult<()> {
    evaluate_input_with_segments(
        state,
        request_id,
        app_id,
        principal_id,
        api_key_id,
        system,
        &mut [],
        messages,
        tools,
        None,
    )
    .await
}

pub(super) fn evaluate_texts_in_memory(
    policies: &[PolicySpec],
    texts: &mut [String],
    max_bytes: usize,
) -> (Vec<RuleHit>, Option<String>) {
    let mut s = ScanState::new(max_bytes);
    for text in texts.iter_mut() {
        s.eval_text(policies, EvalStage::Input, text);
        if s.blocked.is_some() {
            break;
        }
    }
    (s.hits, s.blocked)
}

/// Evaluate pre-loaded output policies across response text (decoded as JSON when
/// `response_format` is active) and any tool-call arguments in one shared `MAX_EVAL_BYTES` budget,
/// recording hits and rolling lockouts once per response.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_output_parts_with_policies(
    db: &PgPool,
    metrics: &ProcessMetrics,
    request_id: Uuid,
    app_id: &str,
    principal_id: Uuid,
    api_key_id: Option<Uuid>,
    policies: &[PolicySpec],
    text: &str,
    tool_calls: &[crate::model::ToolCall],
    response_format: Option<&crate::model::ResponseFormat>,
) -> ApiResult<Result<(String, Vec<crate::model::ToolCall>), String>> {
    if policies.is_empty() {
        return Ok(Ok((text.to_owned(), tool_calls.to_vec())));
    }
    let mut s = ScanState::new(MAX_EVAL_BYTES);

    let safe_text = if let Some(fmt) = response_format {
        crate::guardrails::structured_json::evaluate_structured_output(
            policies,
            text,
            fmt,
            !tool_calls.is_empty(),
            &mut s.remaining,
            &mut s.hits,
            &mut s.blocked,
        )
    } else {
        let mut buf = text.to_owned();
        s.eval_text(policies, EvalStage::Output, &mut buf);
        buf
    };

    let mut safe_tools = Vec::with_capacity(tool_calls.len());
    if s.blocked.is_none() {
        for tc in tool_calls {
            evaluate_immutable_text(
                policies,
                EvalStage::Output,
                &tc.id,
                &mut s.remaining,
                &mut s.hits,
                &mut s.blocked,
                "Tool call id violated a guardrail policy.",
            );
            if s.blocked.is_some() {
                break;
            }
            evaluate_immutable_text(
                policies,
                EvalStage::Output,
                &tc.name,
                &mut s.remaining,
                &mut s.hits,
                &mut s.blocked,
                "Tool call name violated a guardrail policy.",
            );
            if s.blocked.is_some() {
                break;
            }
            let safe_args = evaluate_tool_arguments(
                policies,
                EvalStage::Output,
                &tc.arguments,
                &mut s.remaining,
                &mut s.hits,
                &mut s.blocked,
            );
            if s.blocked.is_some() {
                break;
            }
            safe_tools.push(crate::model::ToolCall {
                id: tc.id.clone(),
                name: tc.name.clone(),
                arguments: safe_args,
                thought_signature: tc.thought_signature.clone(),
            });
        }
    }

    if !s.hits.is_empty() {
        record_hits_and_enforce_locks(
            db,
            metrics,
            HitContext {
                request_id,
                app_id,
                principal_id,
                api_key_id,
                stage: EvalStage::Output,
            },
            policies,
            &s.hits,
        )
        .await?;
    }

    if let Some(reason) = s.blocked {
        Ok(Err(reason))
    } else {
        Ok(Ok((safe_text, safe_tools)))
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;

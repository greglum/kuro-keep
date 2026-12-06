//! Runtime input/output guardrail evaluation for text, tools, schemas, and discrete segments.

use kernel::ApiResult;
use sqlx::PgPool;
use uuid::Uuid;

pub(super) use super::hits::aggregate_hits;
pub(crate) use super::hits::{HitContext, load_policies, record_hits_and_enforce_locks};
use super::{
    engine::{
        EvalStage, GuardrailAction, GuardrailRule, MAX_EVAL_BYTES, PiiKind, PolicySpec, RuleHit,
        evaluate_text_bounded,
    },
    patterns::{card_re, email_re, injection_re, luhn_valid, phone_re, secret_re, ssn_re},
    tool_json::{evaluate_immutable_text, evaluate_tool_arguments, evaluate_tool_definitions},
};
use crate::{
    model::{
        Message, ToolDefinition,
        cache::{join_system_segments, system_separator},
    },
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
    let pending = super::prepared::prepare_input(
        db,
        &state.metrics,
        Some(&state.guardrail_cache),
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

fn count_cross_regex(re: &regex_lite::Regex, text: &str, crosses: &impl Fn(usize, usize) -> bool) -> usize {
    re.find_iter(text).filter(|m| crosses(m.start(), m.end())).count()
}

fn count_cross_card(text: &str, crosses: &impl Fn(usize, usize) -> bool) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0usize;
    for m in card_re().find_iter(text) {
        if !crosses(m.start(), m.end()) {
            continue;
        }
        let prev_digit = m.start() > 0 && bytes[m.start() - 1].is_ascii_digit();
        let next_digit = m.end() < bytes.len() && bytes[m.end()].is_ascii_digit();
        if prev_digit || next_digit {
            continue;
        }
        let digits: Vec<u8> = m
            .as_str()
            .bytes()
            .filter(u8::is_ascii_digit)
            .map(|b| b - b'0')
            .collect();
        if luhn_valid(&digits) {
            count += 1;
        }
    }
    count
}

/// Scan the segments joined exactly as the gateway sends them (`join_system_segments`) for
/// matches that span a separator; matches inside one segment were already scanned.
fn evaluate_cross_segment_system(
    policies: &[PolicySpec],
    system_segments: &[String],
    separators: &[&'static str],
    s: &mut ScanState,
) {
    if system_segments.len() <= 1 || s.blocked.is_some() {
        return;
    }
    let (joined, _) = join_system_segments(system_segments, separators, &[]);
    if joined.len() > s.remaining {
        s.blocked = Some("Content exceeded guardrail size limit.".to_owned());
        return;
    }
    s.remaining = s.remaining.saturating_sub(joined.len());

    // Each separator as the byte range it fills in `joined`.
    let mut sep_ranges = Vec::with_capacity(system_segments.len() - 1);
    let mut off = 0usize;
    for (i, seg) in system_segments[..system_segments.len() - 1].iter().enumerate() {
        off += seg.len();
        let len = system_separator(separators, i).len();
        sep_ranges.push((off, off + len));
        off += len;
    }
    let crosses = |start: usize, end: usize| sep_ranges.iter().any(|&(a, b)| start < b && end > a);

    for policy in policies {
        if !policy.enabled || !policy.stage.matches(EvalStage::Input) {
            continue;
        }
        let mut policy_matched = false;
        for (rule_idx, rule) in policy.rules.iter().enumerate() {
            match rule {
                GuardrailRule::Pii { kinds } => {
                    for &kind in kinds {
                        let count = match kind {
                            PiiKind::Ssn => count_cross_regex(ssn_re(), &joined, &crosses),
                            PiiKind::CreditCard => count_cross_card(&joined, &crosses),
                            PiiKind::Email => count_cross_regex(email_re(), &joined, &crosses),
                            PiiKind::Phone => count_cross_regex(phone_re(), &joined, &crosses),
                            PiiKind::SecretKey => count_cross_regex(secret_re(), &joined, &crosses),
                        };
                        if count > 0 {
                            policy_matched = true;
                            s.hits.push(RuleHit {
                                policy_id: policy.id.clone(),
                                rule_kind: kind.rule_kind().to_owned(),
                                action: policy.action,
                                match_count: count,
                            });
                        }
                    }
                }
                GuardrailRule::Regex { name, .. } => {
                    if let Some(re) = policy.compiled_regex(rule_idx) {
                        let count = count_cross_regex(re, &joined, &crosses);
                        if count > 0 {
                            policy_matched = true;
                            s.hits.push(RuleHit {
                                policy_id: policy.id.clone(),
                                rule_kind: format!("regex:{}", name.trim()),
                                action: policy.action,
                                match_count: count,
                            });
                        }
                    }
                }
                GuardrailRule::PromptInjection => {
                    let count = count_cross_regex(injection_re(), &joined, &crosses);
                    if count > 0 {
                        policy_matched = true;
                        s.hits.push(RuleHit {
                            policy_id: policy.id.clone(),
                            rule_kind: "prompt_injection".to_owned(),
                            action: policy.action,
                            match_count: count,
                        });
                    }
                }
            }
        }
        if policy_matched {
            match policy.action {
                GuardrailAction::Block => {
                    s.blocked = Some(format!("Blocked by guardrail policy '{}'.", policy.display_name));
                    return;
                }
                GuardrailAction::Redact => {
                    s.blocked = Some(
                        "System prompt segments violated a guardrail policy across segment boundaries."
                            .to_owned(),
                    );
                    return;
                }
                GuardrailAction::Audit => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_input_parts(
    policies: &[PolicySpec],
    system: &mut Option<String>,
    system_segments: &mut [String],
    system_separators: &[&'static str],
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
        evaluate_cross_segment_system(policies, system_segments, system_separators, &mut s);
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
                evaluate_immutable_text(
                    policies,
                    EvalStage::Input,
                    tc.thought_signature.as_deref().unwrap_or_default(),
                    &mut s.remaining,
                    &mut s.hits,
                    &mut s.blocked,
                    "Tool call signature violated a guardrail policy.",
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
            evaluate_immutable_text(
                policies,
                EvalStage::Output,
                tc.thought_signature.as_deref().unwrap_or_default(),
                &mut s.remaining,
                &mut s.hits,
                &mut s.blocked,
                "Tool call signature violated a guardrail policy.",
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

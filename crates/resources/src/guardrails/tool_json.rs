//! Structured JSON guardrail evaluation for tool call arguments and tool definitions.
//! Evaluates decoded JSON strings, numbers, booleans, and object keys under the shared
//! `MAX_EVAL_BYTES` budget while preserving exact numeric tokens byte-for-byte, preventing
//! JSON-escape bypasses, and blocking malformed arguments under enforcing output policies.

use std::borrow::Cow;

use serde_json::{Value, value::RawValue};

use super::engine::{EvalStage, GuardrailAction, PolicySpec, RuleHit, evaluate_text_bounded};
use crate::model::ToolDefinition;

pub(super) fn has_enforcing_policy(policies: &[PolicySpec], stage: EvalStage) -> bool {
    policies.iter().any(|p| {
        p.enabled
            && p.stage.matches(stage)
            && matches!(p.action, GuardrailAction::Block | GuardrailAction::Redact)
    })
}

/// Evaluate a non-redactable field (e.g. JSON key, tool name, or JSON primitive):
/// `audit` records hits; `block` or any `redact` match blocks to preserve structure, even when the
/// replacement equals the matched text.
pub(crate) fn evaluate_immutable_text(
    policies: &[PolicySpec],
    stage: EvalStage,
    text: &str,
    remaining: &mut usize,
    hits: &mut Vec<RuleHit>,
    blocked_msg: &mut Option<String>,
    unredactable_msg: &str,
) {
    if blocked_msg.is_some() || text.is_empty() {
        return;
    }
    let out = evaluate_text_bounded(policies, stage, text, *remaining);
    *remaining = remaining.saturating_sub(text.len().max(out.text.len()));
    hits.extend(out.hits);
    if out.blocked {
        *blocked_msg = out
            .block_message
            .or_else(|| Some("Blocked by guardrail policy.".into()));
    } else if out.redacted {
        *blocked_msg = Some(unredactable_msg.to_owned());
    }
}

/// Walk a decoded JSON `Value` under the shared byte budget (used for tool definition schemas
/// where redaction is disallowed so schema semantics are never silently mutated).
pub(crate) fn evaluate_json_value(
    policies: &[PolicySpec],
    stage: EvalStage,
    value: &mut Value,
    allow_string_redaction: bool,
    remaining: &mut usize,
    hits: &mut Vec<RuleHit>,
    blocked_msg: &mut Option<String>,
) {
    if blocked_msg.is_some() {
        return;
    }
    match value {
        Value::Null => {}
        Value::String(s) => {
            if s.is_empty() {
                return;
            }
            let out = evaluate_text_bounded(policies, stage, s, *remaining);
            *remaining = remaining.saturating_sub(s.len().max(out.text.len()));
            hits.extend(out.hits);
            if out.blocked {
                *blocked_msg = out
                    .block_message
                    .or_else(|| Some("Blocked by guardrail policy.".into()));
            } else if out.redacted {
                if allow_string_redaction {
                    *s = out.text;
                } else {
                    *blocked_msg = Some(
                        "Tool schema violated a guardrail policy and could not be safely redacted.".into(),
                    );
                }
            }
        }
        Value::Bool(_) | Value::Number(_) => {
            let raw = value.to_string();
            evaluate_immutable_text(
                policies,
                stage,
                &raw,
                remaining,
                hits,
                blocked_msg,
                "Tool call arguments violated a guardrail policy and could not be safely redacted.",
            );
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                evaluate_json_value(
                    policies,
                    stage,
                    item,
                    allow_string_redaction,
                    remaining,
                    hits,
                    blocked_msg,
                );
                if blocked_msg.is_some() {
                    break;
                }
            }
        }
        Value::Object(map) => {
            for k in map.keys() {
                evaluate_immutable_text(
                    policies,
                    stage,
                    k,
                    remaining,
                    hits,
                    blocked_msg,
                    "Tool call structure violated a guardrail policy and could not be safely redacted.",
                );
                if blocked_msg.is_some() {
                    return;
                }
            }
            for v in map.values_mut() {
                evaluate_json_value(
                    policies,
                    stage,
                    v,
                    allow_string_redaction,
                    remaining,
                    hits,
                    blocked_msg,
                );
                if blocked_msg.is_some() {
                    break;
                }
            }
        }
    }
}

/// Scan a validated RFC 8259 JSON document by token span, evaluating decoded strings, object
/// keys, numbers, and booleans without converting numeric literals through `f64`. Only redacted
/// string-value spans are spliced back, so untouched numbers and keys remain byte-for-byte exact.
pub(super) fn scan_validated_json_arguments(
    policies: &[PolicySpec],
    stage: EvalStage,
    raw: &str,
    forbid_reserved_keys: bool,
    remaining: &mut usize,
    hits: &mut Vec<RuleHit>,
    blocked_msg: &mut Option<String>,
) -> String {
    let b = raw.as_bytes();
    let mut i = 0usize;
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    while i < b.len() && blocked_msg.is_none() {
        match b[i] {
            b' ' | b'\t' | b'\r' | b'\n' | b'{' | b'}' | b'[' | b']' | b':' | b',' => {
                i += 1;
            }
            b'"' => {
                let start = i;
                let mut has_escape = false;
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        has_escape = true;
                        i = (i + 2).min(b.len());
                    } else if b[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                let end = i;
                let mut peek = end;
                while peek < b.len() && matches!(b[peek], b' ' | b'\t' | b'\r' | b'\n') {
                    peek += 1;
                }
                let is_key = b.get(peek) == Some(&b':');
                let token = &raw[start..end];
                let decoded = if has_escape {
                    serde_json::from_str::<String>(token).map(Cow::Owned)
                } else {
                    serde_json::from_str::<&str>(token).map(Cow::Borrowed)
                };
                let Ok(decoded) = decoded else {
                    *blocked_msg = Some("Malformed tool call arguments could not be verified.".into());
                    return String::new();
                };
                if is_key {
                    if forbid_reserved_keys && decoded.starts_with("$serde_json::") {
                        *blocked_msg = Some("Tool call arguments contain a reserved JSON key.".into());
                        return String::new();
                    }
                    evaluate_immutable_text(
                        policies,
                        stage,
                        &decoded,
                        remaining,
                        hits,
                        blocked_msg,
                        "Tool call structure violated a guardrail policy and could not be safely redacted.",
                    );
                } else if !decoded.is_empty() {
                    let out = evaluate_text_bounded(policies, stage, &decoded, *remaining);
                    *remaining = remaining.saturating_sub(decoded.len().max(out.text.len()));
                    hits.extend(out.hits);
                    if out.blocked {
                        *blocked_msg = out
                            .block_message
                            .or_else(|| Some("Blocked by guardrail policy.".into()));
                    } else if out.text != decoded {
                        let Ok(encoded) = serde_json::to_string(&out.text) else {
                            *blocked_msg = Some("Tool call argument redaction failed.".into());
                            return String::new();
                        };
                        replacements.push((start, end, encoded));
                    }
                }
            }
            _ => {
                let start = i;
                while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b':')
                {
                    i += 1;
                }
                let tok = &raw[start..i];
                evaluate_immutable_text(
                    policies,
                    stage,
                    tok,
                    remaining,
                    hits,
                    blocked_msg,
                    "Tool call arguments violated a guardrail policy and could not be safely redacted.",
                );
            }
        }
    }
    if blocked_msg.is_some() {
        return String::new();
    }
    if replacements.is_empty() {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    for (start, end, repl) in replacements {
        out.push_str(&raw[cursor..start]);
        out.push_str(&repl);
        cursor = end;
    }
    out.push_str(&raw[cursor..]);
    out
}

/// Evaluate serialized JSON tool arguments. Valid JSON is scanned token-by-token so numeric
/// literals keep exact precision while escaped strings are decoded before inspection.
/// Under an enforcing output policy, empty, whitespace-only, or malformed JSON blocks so
/// truncated or escaped violations can never slip past guardrails.
pub(crate) fn evaluate_tool_arguments(
    policies: &[PolicySpec],
    stage: EvalStage,
    raw: &str,
    remaining: &mut usize,
    hits: &mut Vec<RuleHit>,
    blocked_msg: &mut Option<String>,
) -> String {
    if blocked_msg.is_some() {
        return raw.to_owned();
    }
    if stage == EvalStage::Input && raw.trim().is_empty() {
        return raw.to_owned();
    }
    if serde_json::from_str::<&RawValue>(raw).is_ok() {
        return scan_validated_json_arguments(policies, stage, raw, true, remaining, hits, blocked_msg);
    }
    evaluate_immutable_text(
        policies,
        stage,
        raw,
        remaining,
        hits,
        blocked_msg,
        "Malformed tool call arguments violated a guardrail policy.",
    );
    if blocked_msg.is_none() && stage == EvalStage::Output && has_enforcing_policy(policies, stage) {
        *blocked_msg =
            Some("Malformed tool call arguments could not be verified by output guardrails.".into());
    }
    raw.to_owned()
}

/// Evaluate model-visible tool definitions (`name`, `description`, `parameters`) under the
/// shared input byte budget. Descriptions may be redacted in place; tool names and JSON
/// Schema parameters block if a redact or block policy matches.
pub(crate) fn evaluate_tool_definitions(
    policies: &[PolicySpec],
    tools: &mut [ToolDefinition],
    remaining: &mut usize,
    hits: &mut Vec<RuleHit>,
    blocked_msg: &mut Option<String>,
) {
    for t in tools.iter_mut() {
        evaluate_immutable_text(
            policies,
            EvalStage::Input,
            &t.name,
            remaining,
            hits,
            blocked_msg,
            "Tool name violated a guardrail policy.",
        );
        if blocked_msg.is_some() {
            return;
        }
        if let Some(desc) = t.description.as_mut() {
            let orig_len = desc.len();
            let out = evaluate_text_bounded(policies, EvalStage::Input, desc, *remaining);
            *remaining = remaining.saturating_sub(orig_len.max(out.text.len()));
            hits.extend(out.hits);
            if out.blocked {
                *blocked_msg = out
                    .block_message
                    .or_else(|| Some("Blocked by guardrail policy.".into()));
                return;
            }
            *desc = out.text;
        }
        evaluate_json_value(
            policies,
            EvalStage::Input,
            &mut t.parameters,
            false,
            remaining,
            hits,
            blocked_msg,
        );
        if blocked_msg.is_some() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::guardrails::engine::{
        GuardrailAction, GuardrailRule, GuardrailStage, MAX_EVAL_BYTES, PiiKind,
    };

    fn redact_email_policy() -> PolicySpec {
        PolicySpec::new(
            "pii".into(),
            "PII".into(),
            GuardrailStage::Both,
            GuardrailAction::Redact,
            true,
            vec![GuardrailRule::Pii {
                kinds: vec![PiiKind::Email, PiiKind::Phone],
            }],
            None,
        )
    }

    #[test]
    fn decoded_json_catches_unicode_escapes_and_preserves_huge_integers_verbatim() {
        let policies = [redact_email_policy()];
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let escaped = r#"{"big_id":99999999999999999999999999999,"email":"alice\u0040example.com"}"#;
        let out = evaluate_tool_arguments(
            &policies,
            EvalStage::Input,
            escaped,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(blocked.is_none());
        assert!(
            out.contains("\"big_id\":99999999999999999999999999999,"),
            "numeric literal beyond u64::MAX must stay byte-for-byte intact: {out}"
        );
        assert!(out.contains("\"email\":\"[REDACTED:EMAIL]\""), "{out}");
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn audit_only_policy_preserves_exact_bytes_including_large_numbers() {
        let audit_policy = PolicySpec::new(
            "audit".into(),
            "Audit".into(),
            GuardrailStage::Output,
            GuardrailAction::Audit,
            true,
            vec![GuardrailRule::Pii {
                kinds: vec![PiiKind::Email],
            }],
            None,
        );
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let raw = r#"{"id":123456789012345678901234567890,"email":"a@example.com"}"#;
        let out = evaluate_tool_arguments(
            &[audit_policy],
            EvalStage::Output,
            raw,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(blocked.is_none());
        assert_eq!(out, raw);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn reserved_tool_argument_keys_block_in_both_string_encodings() {
        let policies = [redact_email_policy()];
        for raw in [
            r#"{"$serde_json::label":"ok"}"#,
            r#"{"\u0024serde_json::label":"ok"}"#,
        ] {
            let mut remaining = MAX_EVAL_BYTES;
            let mut hits = Vec::new();
            let mut blocked = None;
            let out = evaluate_tool_arguments(
                &policies,
                EvalStage::Output,
                raw,
                &mut remaining,
                &mut hits,
                &mut blocked,
            );
            assert!(out.is_empty());
            assert_eq!(
                blocked.as_deref(),
                Some("Tool call arguments contain a reserved JSON key.")
            );
        }
    }

    #[test]
    fn malformed_and_empty_output_arguments_block_under_enforcing_policy() {
        let policies = [redact_email_policy()];
        for bad in [r#"{"email":"alice\u0040example.com"#, "", "   "] {
            let mut rem = MAX_EVAL_BYTES;
            let mut hits = Vec::new();
            let mut blocked = None;
            let _ = evaluate_tool_arguments(
                &policies,
                EvalStage::Output,
                bad,
                &mut rem,
                &mut hits,
                &mut blocked,
            );
            assert!(
                blocked.is_some(),
                "enforcing output policy must block malformed/empty arguments: {bad:?}"
            );
        }
    }

    #[test]
    fn unredactable_numeric_primitive_blocks_instead_of_corrupting_json() {
        let policies = [PolicySpec::new(
            "rx".into(),
            "RX".into(),
            GuardrailStage::Both,
            GuardrailAction::Redact,
            true,
            vec![GuardrailRule::Regex {
                name: "pin".into(),
                pattern: "123456".into(),
                replacement: Some("[MASK]".into()),
            }],
            None,
        )];
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let _ = evaluate_tool_arguments(
            &policies,
            EvalStage::Output,
            r#"{"pin":123456}"#,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(blocked.is_some(), "redacting an unquoted number must block");
    }

    #[test]
    fn null_primitive_is_evaluated_by_guardrail_rules() {
        let policies = [PolicySpec::new(
            "no-null".into(),
            "No Null".into(),
            GuardrailStage::Output,
            GuardrailAction::Block,
            true,
            vec![GuardrailRule::Regex {
                name: "null-val".into(),
                pattern: "^null$".into(),
                replacement: None,
            }],
            None,
        )];
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let _ = evaluate_tool_arguments(
            &policies,
            EvalStage::Output,
            r#"{"target":null}"#,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(
            blocked.is_some(),
            "Block rule matching ^null$ must block null value"
        );
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn tool_definition_schema_violation_blocks_without_mutating_schema() {
        let policies = [redact_email_policy()];
        let mut tools = vec![ToolDefinition {
            name: "send".into(),
            description: Some("Email alice@example.com".into()),
            parameters: json!({
                "type": "object",
                "properties": { "target": { "type": "string", "default": "bob@example.com" } }
            }),
            strict: None,
        }];
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        evaluate_tool_definitions(&policies, &mut tools, &mut rem, &mut hits, &mut blocked);
        assert!(blocked.is_some(), "schema PII match must block");
        assert!(!hits.is_empty());
    }
}

use serde_json::json;

use super::*;
use crate::guardrails::engine::{GuardrailAction, GuardrailRule, GuardrailStage, MAX_EVAL_BYTES, PiiKind};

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

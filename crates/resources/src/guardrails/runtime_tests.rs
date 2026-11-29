use serde_json::json;

use super::*;
use crate::model::Role;

fn shrink_policy() -> Vec<PolicySpec> {
    vec![PolicySpec::new(
        "shrink-redact".into(),
        "Shrink".into(),
        GuardrailStage::Input,
        GuardrailAction::Redact,
        true,
        vec![GuardrailRule::Regex {
            name: "shrink".into(),
            pattern: "A{30}".into(),
            replacement: Some("x".into()),
        }],
        None,
    )]
}

#[test]
fn batch_budget_charges_original_length_when_redaction_shrinks_text() {
    let policies = shrink_policy();
    let mut texts = vec!["A".repeat(30), "B".repeat(15)];
    // Original total is 45 > 40, while redacted total would be 1 + 15 = 16 <= 40.
    let (_hits, blocked) = evaluate_texts_in_memory(&policies, &mut texts, 40);
    assert!(
        blocked.is_some(),
        "batch exceeding original byte cap must fail closed even after shrinking redaction"
    );
}

#[test]
fn tool_description_redaction_charges_original_length_before_messages() {
    let policies = shrink_policy();
    let mut system = None;
    let mut tools = vec![ToolDefinition {
        name: "lookup".into(),
        description: Some("A".repeat(30)),
        parameters: json!({}),
        strict: None,
    }];
    let mut messages = vec![Message::text(Role::User, "B".repeat(15))];
    // Tool name (6) + original tool description (30) + message (15) = 51 > 45;
    // charging only the redacted description (1) would falsely allow 6 + 1 + 15 = 22 <= 45.
    let (_hits, blocked) = evaluate_input_parts(&policies, &mut system, &mut messages, &mut tools, None, 45);
    assert!(
        blocked.is_some(),
        "tool description followed by message content must fail closed on original byte cap"
    );
}

#[test]
fn policy_spec_new_precompiles_custom_regex_and_evaluates_multiple_inputs() {
    let policies = [PolicySpec::new(
        "rx".into(),
        "RX".into(),
        GuardrailStage::Input,
        GuardrailAction::Redact,
        true,
        vec![GuardrailRule::Regex {
            name: "secret-tag".into(),
            pattern: r"TOK-[0-9]{4}".into(),
            replacement: Some("[MASK]".into()),
        }],
        None,
    )];
    let mut texts = vec!["first TOK-1234".to_owned(), "second TOK-5678".to_owned()];
    let (hits, blocked) = evaluate_texts_in_memory(&policies, &mut texts, MAX_EVAL_BYTES);
    assert!(blocked.is_none());
    assert_eq!(texts, vec!["first [MASK]", "second [MASK]"]);
    assert_eq!(hits.len(), 2);
}

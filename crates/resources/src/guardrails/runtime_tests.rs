use serde_json::json;

use super::*;
use crate::model::Role;

fn shrink_policy() -> Vec<PolicySpec> {
    vec![PolicySpec {
        id: "shrink-redact".into(),
        display_name: "Shrink".into(),
        stage: GuardrailStage::Input,
        action: GuardrailAction::Redact,
        enabled: true,
        rules: vec![GuardrailRule::Regex {
            name: "shrink".into(),
            pattern: "A{30}".into(),
            replacement: Some("x".into()),
        }],
        hit_limit: None,
    }]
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

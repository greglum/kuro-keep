use serde_json::json;

use super::*;
use crate::guardrails::engine::{GuardrailAction, GuardrailRule, GuardrailStage};
use crate::model::{Role, ToolCall};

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
    let (_hits, blocked) = evaluate_input_parts(
        &policies,
        &mut system,
        &mut [],
        &[],
        &mut messages,
        &mut tools,
        None,
        45,
    );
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

#[test]
fn tool_call_ids_and_system_segments_are_evaluated_in_place() {
    let email_redact = [PolicySpec::new(
        "email-redact".into(),
        "Email".into(),
        GuardrailStage::Input,
        GuardrailAction::Redact,
        true,
        vec![GuardrailRule::Pii {
            kinds: vec![crate::guardrails::engine::PiiKind::Email],
        }],
        None,
    )];

    let mut segs = vec![
        "Managed prompt".to_owned(),
        "Contact alice@example.com".to_owned(),
    ];
    let mut messages = vec![Message::text(Role::User, "hi")];
    let (_hits, blocked) = evaluate_input_parts(
        &email_redact,
        &mut None,
        &mut segs,
        &[],
        &mut messages,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert!(blocked.is_none());
    assert_eq!(segs[0], "Managed prompt");
    assert!(!segs[1].contains("alice@example.com"));

    let mut assistant_bad_id = vec![Message {
        role: Role::Assistant,
        content: String::new(),
        tool_calls: vec![ToolCall {
            id: "call_alice@example.com".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
            thought_signature: None,
        }],
        tool_call_id: None,
        tool_name: None,
    }];
    let (_hits, id_blocked) = evaluate_input_parts(
        &email_redact,
        &mut None,
        &mut [],
        &[],
        &mut assistant_bad_id,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert!(
        id_blocked.is_some(),
        "matching tc.id must fail closed on redact policy"
    );

    let mut tool_msg_bad_id = vec![Message {
        role: Role::Tool,
        content: "ok".into(),
        tool_calls: Vec::new(),
        tool_call_id: Some("call_alice@example.com".into()),
        tool_name: Some("lookup".into()),
    }];
    let (_hits, msg_id_blocked) = evaluate_input_parts(
        &email_redact,
        &mut None,
        &mut [],
        &[],
        &mut tool_msg_bad_id,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert!(
        msg_id_blocked.is_some(),
        "matching msg.tool_call_id must fail closed on redact policy"
    );
}

fn secret_token_policy(id: &str, action: GuardrailAction, pattern: &str) -> Vec<PolicySpec> {
    vec![PolicySpec::new(
        id.into(),
        id.into(),
        GuardrailStage::Input,
        action,
        true,
        vec![GuardrailRule::Regex {
            name: "tok".into(),
            pattern: pattern.into(),
            replacement: Some("MASK".into()),
        }],
        None,
    )]
}

#[test]
fn cross_segment_system_prompt_policies_catch_boundary_matches_without_double_counting() {
    let mut segs = vec!["prefix secret".into(), "token suffix".into()];
    let mut msgs = vec![Message::text(Role::User, "hi")];
    let (hits, blocked) = evaluate_input_parts(
        &secret_token_policy("blk", GuardrailAction::Block, r"secret\s+token"),
        &mut None,
        &mut segs,
        &[],
        &mut msgs,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert!(blocked.is_some());
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].match_count, 1);

    let mut segs = vec!["prefix secret".into(), "token suffix".into()];
    let (hits, blocked) = evaluate_input_parts(
        &secret_token_policy("red", GuardrailAction::Redact, r"secret\s+token"),
        &mut None,
        &mut segs,
        &[],
        &mut msgs,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert_eq!(
        blocked.as_deref(),
        Some("System prompt segments violated a guardrail policy across segment boundaries.")
    );
    assert_eq!(hits.len(), 1);

    // Intra-segment Audit records 1 hit (no double-counting), while cross-segment Audit adds 1.
    let mut segs = vec!["secret".into(), "other".into()];
    let (hits, blocked) = evaluate_input_parts(
        &secret_token_policy("aud-intra", GuardrailAction::Audit, r"secret"),
        &mut None,
        &mut segs,
        &[],
        &mut msgs,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert!(blocked.is_none());
    assert_eq!(hits.iter().map(|h| h.match_count).sum::<usize>(), 1);

    let mut segs = vec!["prefix secret".into(), "token suffix".into()];
    let (hits, blocked) = evaluate_input_parts(
        &secret_token_policy("aud-cross", GuardrailAction::Audit, r"secret\s+token"),
        &mut None,
        &mut segs,
        &[],
        &mut msgs,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert!(blocked.is_none());
    assert_eq!(hits.iter().map(|h| h.match_count).sum::<usize>(), 1);

    // Intra-segment Redact whose replacement contains the same token must not falsely block across
    // segments unless a match spans the `\n\n` boundary.
    let self_repl = vec![PolicySpec::new(
        "self-red".into(),
        "SelfRed".into(),
        GuardrailStage::Input,
        GuardrailAction::Redact,
        true,
        vec![GuardrailRule::Regex {
            name: "tok".into(),
            pattern: r"rawsecret".into(),
            replacement: Some("masked_rawsecret".into()),
        }],
        None,
    )];
    let mut segs = vec!["first rawsecret".into(), "second ok".into()];
    let (_hits, blocked) = evaluate_input_parts(
        &self_repl,
        &mut None,
        &mut segs,
        &[],
        &mut msgs,
        &mut [],
        None,
        MAX_EVAL_BYTES,
    );
    assert!(blocked.is_none());
    assert_eq!(segs[0], "first masked_rawsecret");

    // The scan joins segments with the separators the gateway sends: a single newline here, as
    // `/v1/messages` joins system blocks, so a newline-sensitive policy still blocks.
    let nl_block = secret_token_policy("nl", GuardrailAction::Block, r"secret\ntoken");
    for (seps, blocks) in [(&["\n"][..], true), (&[][..], false)] {
        let mut segs = vec!["prefix secret".into(), "token suffix".into()];
        let (_hits, blocked) = evaluate_input_parts(
            &nl_block,
            &mut None,
            &mut segs,
            seps,
            &mut msgs,
            &mut [],
            None,
            MAX_EVAL_BYTES,
        );
        assert_eq!(blocked.is_some(), blocks, "{seps:?}");
    }
}

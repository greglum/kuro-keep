//! Structured JSON output guardrail evaluation for `/v1/chat/completions` `response_format`.
//! Evaluates policies in priority order, combining decoded token-by-token inspection (catching
//! JSON-escaped PII, keeping keys and primitives immutable, and re-validating redacted strings
//! against `response_format`) with whole-response inspection (preserving cross-field regex rules),
//! aggregating hits once per `(policy_id, rule_kind, action)` per response, and failing closed on
//! empty or malformed non-tool responses under enforcing policies.

use serde_json::{Value, value::RawValue};

use super::{
    engine::{EvalStage, GuardrailAction, PolicySpec, RuleHit},
    runtime::aggregate_hits,
    tool_json::{evaluate_immutable_text, has_enforcing_policy, scan_validated_json_arguments},
};
use crate::model::ResponseFormat;

/// Merge whole-response hits without double-counting matches already seen on individual tokens.
fn merge_whole_hits(into: &mut Vec<RuleHit>, whole: Vec<RuleHit>) {
    for h in whole {
        if let Some(existing) = into
            .iter_mut()
            .find(|e| e.policy_id == h.policy_id && e.rule_kind == h.rule_kind && e.action == h.action)
        {
            existing.match_count = existing.match_count.max(h.match_count);
        } else {
            into.push(h);
        }
    }
}

/// Re-encode JSON string tokens in a validated JSON document so unnecessary `\uXXXX` escapes
/// become literal characters while preserving surrounding whitespace, key order, duplicate keys,
/// and exact numeric literals.
fn normalize_json_escapes(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut cursor = 0usize;
    while i < b.len() {
        if b[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < b.len() {
            if b[i] == b'\\' {
                i = (i + 2).min(b.len());
            } else if b[i] == b'"' {
                i += 1;
                break;
            } else {
                i += 1;
            }
        }
        let token = &raw[start..i];
        if token.contains("\\u")
            && let Ok(decoded) = serde_json::from_str::<String>(token)
            && let Ok(reencoded) = serde_json::to_string(&decoded)
            && reencoded != token
        {
            out.push_str(&raw[cursor..start]);
            out.push_str(&reencoded);
            cursor = i;
        }
    }
    out.push_str(&raw[cursor..]);
    out
}

fn check_whole_policy(
    policy: &[PolicySpec],
    doc: &str,
    budget: usize,
    whole_hits: &mut Vec<RuleHit>,
    blocked_msg: &mut Option<String>,
) {
    let mut b1 = budget;
    evaluate_immutable_text(
        policy,
        EvalStage::Output,
        doc,
        &mut b1,
        whole_hits,
        blocked_msg,
        "Structured response violated a guardrail policy and could not be safely redacted.",
    );
    if blocked_msg.is_none() && doc.contains("\\u") {
        let normalized = normalize_json_escapes(doc);
        if normalized != doc {
            let mut b2 = budget;
            evaluate_immutable_text(
                policy,
                EvalStage::Output,
                &normalized,
                &mut b2,
                whole_hits,
                blocked_msg,
                "Structured response violated a guardrail policy and could not be safely redacted.",
            );
        }
    }
}

/// Evaluate a model's serialized JSON response when `response_format` (`json_object` or
/// `json_schema`) is active.
pub(crate) fn evaluate_structured_output(
    policies: &[PolicySpec],
    raw: &str,
    fmt: &ResponseFormat,
    has_tool_calls: bool,
    remaining: &mut usize,
    hits: &mut Vec<RuleHit>,
    blocked_msg: &mut Option<String>,
) -> String {
    if blocked_msg.is_some() {
        return raw.to_owned();
    }
    if raw.is_empty() && has_tool_calls {
        return String::new();
    }
    let start_remaining = *remaining;
    if !raw.is_empty() && serde_json::from_str::<Box<RawValue>>(raw).is_ok() {
        let mut current = raw.to_owned();
        let mut collected: Vec<RuleHit> = Vec::new();
        for policy in policies {
            if !policy.enabled || !policy.stage.matches(EvalStage::Output) {
                continue;
            }
            let single = std::slice::from_ref(policy);
            let mut token_hits = Vec::new();
            let mut whole_hits = Vec::new();
            if policy.action == GuardrailAction::Block {
                // Evaluate whole-response block rules in policy order before any lower-priority
                // redaction can strip text a higher-priority cross-field block rule matches.
                check_whole_policy(single, &current, start_remaining, &mut whole_hits, blocked_msg);
            }
            if blocked_msg.is_none() {
                let mut scan_budget = start_remaining;
                let next = scan_validated_json_arguments(
                    single,
                    EvalStage::Output,
                    &current,
                    false,
                    &mut scan_budget,
                    &mut token_hits,
                    blocked_msg,
                );
                if blocked_msg.is_none() && policy.action != GuardrailAction::Block {
                    check_whole_policy(single, &next, start_remaining, &mut whole_hits, blocked_msg);
                }
                if blocked_msg.is_none() {
                    current = next;
                }
            }
            let mut aggregated = aggregate_hits(&token_hits);
            merge_whole_hits(&mut aggregated, whole_hits);
            collected.extend(aggregated);
            if blocked_msg.is_some() {
                break;
            }
        }
        hits.extend(collected);
        if blocked_msg.is_none() && current != raw {
            let valid_after = serde_json::from_str::<Value>(&current).is_ok_and(|val| match fmt {
                ResponseFormat::JsonObject => val.is_object(),
                ResponseFormat::JsonSchema(rs) => crate::decide::schema::valid(&rs.schema, &val),
            });
            if !valid_after {
                *blocked_msg = Some(
                    "Structured response violated a guardrail policy and could not be redacted without breaking response_format."
                        .into(),
                );
            }
        }
        *remaining = start_remaining.saturating_sub(current.len().max(raw.len()));
        return if blocked_msg.is_some() {
            String::new()
        } else {
            current
        };
    }
    evaluate_immutable_text(
        policies,
        EvalStage::Output,
        raw,
        remaining,
        hits,
        blocked_msg,
        "Malformed structured response violated a guardrail policy.",
    );
    if blocked_msg.is_none() && has_enforcing_policy(policies, EvalStage::Output) {
        *blocked_msg =
            Some("Malformed structured response could not be verified by output guardrails.".into());
    }
    raw.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guardrails::engine::{
        GuardrailAction, GuardrailRule, GuardrailStage, MAX_EVAL_BYTES, PiiKind,
    };

    fn regex_block(pattern: &str) -> PolicySpec {
        PolicySpec {
            id: "cross-field".into(),
            display_name: "Cross field".into(),
            stage: GuardrailStage::Output,
            action: GuardrailAction::Block,
            enabled: true,
            rules: vec![GuardrailRule::Regex {
                name: "pair".into(),
                pattern: pattern.into(),
                replacement: None,
            }],
            hit_limit: None,
        }
    }

    fn pii_policy(id: &str, action: GuardrailAction) -> PolicySpec {
        PolicySpec {
            id: id.into(),
            display_name: id.into(),
            stage: GuardrailStage::Output,
            action,
            enabled: true,
            rules: vec![GuardrailRule::Pii {
                kinds: vec![PiiKind::Ssn],
            }],
            hit_limit: None,
        }
    }

    #[test]
    fn whole_response_regex_matches_key_and_value_including_unicode_escapes() {
        let policies = vec![regex_block(r#""secret_field": "42""#)];
        for raw in [r#"{"secret_field": "42"}"#, r#"{"secret_field": "\u00342"}"#] {
            let mut rem = MAX_EVAL_BYTES;
            let mut hits = Vec::new();
            let mut blocked = None;
            let _ = evaluate_structured_output(
                &policies,
                raw,
                &ResponseFormat::JsonObject,
                false,
                &mut rem,
                &mut hits,
                &mut blocked,
            );
            assert!(blocked.is_some(), "expected block for {raw}");
            assert_eq!(hits.len(), 1);
        }
    }

    #[test]
    fn higher_priority_whole_response_block_beats_lower_priority_token_redaction() {
        // Priority-ordered slice: cross-field block comes before PII redaction.
        let policies = vec![
            regex_block(r#""ssn_field": "123-45-6789""#),
            pii_policy("redact-ssn", GuardrailAction::Redact),
        ];
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let _ = evaluate_structured_output(
            &policies,
            r#"{"ssn_field": "123-45-6789"}"#,
            &ResponseFormat::JsonObject,
            false,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(
            blocked.is_some(),
            "higher-priority cross-field block must fire before lower-priority token redaction"
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].policy_id, "cross-field");
    }

    #[test]
    fn multiple_matching_fields_aggregate_into_one_hit_row_with_summed_match_count() {
        let policies = vec![pii_policy("audit-ssn", GuardrailAction::Audit)];
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let out = evaluate_structured_output(
            &policies,
            r#"{"a":"123-45-6789","b":"987-65-4321"}"#,
            &ResponseFormat::JsonObject,
            false,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(blocked.is_none());
        assert_eq!(out, r#"{"a":"123-45-6789","b":"987-65-4321"}"#);
        assert_eq!(hits.len(), 1, "one response must emit one hit row per rule");
        assert_eq!(hits[0].match_count, 2);
    }

    #[test]
    fn empty_structured_output_blocks_without_tool_calls_and_allows_with_tool_calls() {
        let policies = vec![regex_block("never")];
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let _ = evaluate_structured_output(
            &policies,
            "",
            &ResponseFormat::JsonObject,
            false,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(blocked.is_some(), "empty non-tool response must fail closed");

        let mut rem2 = MAX_EVAL_BYTES;
        let mut hits2 = Vec::new();
        let mut blocked2 = None;
        let out = evaluate_structured_output(
            &policies,
            "",
            &ResponseFormat::JsonObject,
            true,
            &mut rem2,
            &mut hits2,
            &mut blocked2,
        );
        assert!(blocked2.is_none(), "empty content with tool_calls must pass");
        assert!(out.is_empty());
    }

    #[test]
    fn audit_only_policy_allows_serde_json_prefixed_keys_in_json_object() {
        let policies = vec![pii_policy("audit-ssn", GuardrailAction::Audit)];
        let raw = r#"{"$serde_json::label":"ok"}"#;
        let mut rem = MAX_EVAL_BYTES;
        let mut hits = Vec::new();
        let mut blocked = None;
        let out = evaluate_structured_output(
            &policies,
            raw,
            &ResponseFormat::JsonObject,
            false,
            &mut rem,
            &mut hits,
            &mut blocked,
        );
        assert!(
            blocked.is_none(),
            "audit-only policy must not reject $serde_json:: keys"
        );
        assert!(hits.is_empty());
        assert_eq!(out, raw);
    }
}

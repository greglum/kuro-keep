use regex_lite::Regex;

use super::super::patterns::{
    TextHints, card_re, email_re, injection_re, luhn_valid, phone_re, secret_re, ssn_re,
};
use super::{
    EvalOutcome, EvalStage, GuardrailAction, GuardrailRule, MAX_EVAL_BYTES, PiiKind, PolicySpec, RuleHit,
};

fn push_chunk(out: &mut String, chunk: &str, max_bytes: usize) -> Result<(), ()> {
    if out.len().saturating_add(chunk.len()) > max_bytes {
        return Err(());
    }
    out.push_str(chunk);
    Ok(())
}

fn apply_regex(
    re: &Regex,
    text: &mut String,
    redact: bool,
    repl: &str,
    max_bytes: usize,
) -> Result<usize, ()> {
    if !redact {
        return Ok(re.find_iter(text).count());
    }
    let mut out = String::new();
    let mut cursor = 0usize;
    let mut count = 0usize;
    for m in re.find_iter(text) {
        count += 1;
        push_chunk(&mut out, &text[cursor..m.start()], max_bytes)?;
        push_chunk(&mut out, repl, max_bytes)?;
        cursor = m.end();
    }
    if count > 0 {
        push_chunk(&mut out, &text[cursor..], max_bytes)?;
        *text = out;
    }
    Ok(count)
}

fn apply_credit_card(text: &mut String, redact: bool, max_bytes: usize) -> Result<usize, ()> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    for m in card_re().find_iter(text) {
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
            spans.push((m.start(), m.end()));
        }
    }
    if !spans.is_empty() && redact {
        let mut out = String::new();
        let mut cursor = 0;
        for (start, end) in &spans {
            push_chunk(&mut out, &text[cursor..*start], max_bytes)?;
            push_chunk(&mut out, PiiKind::CreditCard.tag(), max_bytes)?;
            cursor = *end;
        }
        push_chunk(&mut out, &text[cursor..], max_bytes)?;
        *text = out;
    }
    Ok(spans.len())
}

pub fn evaluate_text(policies: &[PolicySpec], stage: EvalStage, input: &str) -> EvalOutcome {
    evaluate_text_bounded(policies, stage, input, MAX_EVAL_BYTES)
}

pub fn evaluate_text_bounded(
    policies: &[PolicySpec],
    stage: EvalStage,
    input: &str,
    max_bytes: usize,
) -> EvalOutcome {
    if input.len() > max_bytes {
        return EvalOutcome {
            text: String::new(),
            blocked: true,
            block_message: Some("Content exceeded guardrail size limit.".to_owned()),
            redacted: false,
            hits: Vec::new(),
        };
    }
    let mut text = input.to_owned();
    // Scanned on first use by a built-in rule and cleared whenever a redaction rewrites `text`,
    // since a replacement can add or join the bytes a later detector needs.
    let mut hints: Option<TextHints> = None;
    let mut hits = Vec::new();
    let mut redacted = false;
    let overflow = |redacted: bool, hits: Vec<RuleHit>| EvalOutcome {
        text: String::new(),
        blocked: true,
        block_message: Some("Content exceeded guardrail expansion limit.".to_owned()),
        redacted,
        hits,
    };

    for policy in policies {
        if !policy.enabled || !policy.stage.matches(stage) {
            continue;
        }
        let redact = policy.action == GuardrailAction::Redact;
        let mut policy_matched = false;

        for (rule_idx, rule) in policy.rules.iter().enumerate() {
            match rule {
                GuardrailRule::Pii { kinds } => {
                    for &kind in kinds {
                        if !hints
                            .get_or_insert_with(|| TextHints::scan(&text))
                            .may_match_pii(kind)
                        {
                            continue;
                        }
                        let res = match kind {
                            PiiKind::Ssn => apply_regex(ssn_re(), &mut text, redact, kind.tag(), max_bytes),
                            PiiKind::CreditCard => apply_credit_card(&mut text, redact, max_bytes),
                            PiiKind::Email => {
                                apply_regex(email_re(), &mut text, redact, kind.tag(), max_bytes)
                            }
                            PiiKind::Phone => {
                                apply_regex(phone_re(), &mut text, redact, kind.tag(), max_bytes)
                            }
                            PiiKind::SecretKey => {
                                apply_regex(secret_re(), &mut text, redact, kind.tag(), max_bytes)
                            }
                        };
                        let Ok(count) = res else {
                            return overflow(redacted, hits);
                        };
                        if count > 0 {
                            policy_matched = true;
                            if redact {
                                redacted = true;
                                hints = None;
                            }
                            hits.push(RuleHit {
                                policy_id: policy.id.clone(),
                                rule_kind: kind.rule_kind().to_owned(),
                                action: policy.action,
                                match_count: count,
                            });
                        }
                    }
                }
                GuardrailRule::Regex {
                    name,
                    pattern: _,
                    replacement,
                } => {
                    if let Some(re) = policy.compiled_regex(rule_idx) {
                        let repl = replacement.as_deref().unwrap_or("[REDACTED]");
                        let Ok(count) = apply_regex(re, &mut text, redact, repl, max_bytes) else {
                            return overflow(redacted, hits);
                        };
                        if count > 0 {
                            policy_matched = true;
                            if redact {
                                redacted = true;
                                hints = None;
                            }
                            hits.push(RuleHit {
                                policy_id: policy.id.clone(),
                                rule_kind: format!("regex:{}", name.trim()),
                                action: policy.action,
                                match_count: count,
                            });
                        }
                    }
                }
                GuardrailRule::PromptInjection => {
                    if !hints
                        .get_or_insert_with(|| TextHints::scan(&text))
                        .may_match_injection()
                    {
                        continue;
                    }
                    let Ok(count) = apply_regex(
                        injection_re(),
                        &mut text,
                        redact,
                        "[REDACTED:INJECTION]",
                        max_bytes,
                    ) else {
                        return overflow(redacted, hits);
                    };
                    if count > 0 {
                        policy_matched = true;
                        if redact {
                            redacted = true;
                            hints = None;
                        }
                        hits.push(RuleHit {
                            policy_id: policy.id.clone(),
                            rule_kind: "prompt_injection".to_owned(),
                            action: policy.action,
                            match_count: count,
                        });
                    }
                }
            }
        }

        if policy_matched && policy.action == GuardrailAction::Block {
            return EvalOutcome {
                text,
                blocked: true,
                block_message: Some(format!("Blocked by guardrail policy '{}'.", policy.display_name)),
                redacted,
                hits,
            };
        }
    }

    EvalOutcome {
        text,
        blocked: false,
        block_message: None,
        redacted,
        hits,
    }
}

//! Compiled linear-time regex patterns and Luhn check for built-in guardrail detectors.

use std::sync::OnceLock;

use regex_lite::{Regex, RegexBuilder};

const REGEX_SIZE_LIMIT: usize = 256 * 1024;

pub(super) fn compile_custom(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("Invalid regex pattern: {e}"))
}

fn builtin_regex(pattern: &str, case_insensitive: bool) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .expect("builtin guardrail pattern must compile")
}

pub(super) fn ssn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| builtin_regex(r"\b\d{3}-\d{2}-\d{4}\b", false))
}

pub(super) fn card_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| builtin_regex(r"(?:\d[ -]?){12,18}\d", false))
}

pub(super) fn email_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| builtin_regex(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b", false))
}

pub(super) fn phone_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        builtin_regex(
            r"(?:\+?1[-.\s]?)?(?:\(\d{3}\)|\b\d{3})[-.\s]\d{3}[-.\s]\d{4}\b",
            false,
        )
    })
}

pub(super) fn secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        builtin_regex(
            r"(?:(?:kkp|kgk)_[A-Za-z0-9_-]{8}\.[A-Za-z0-9_-]{16,128}|sk-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|ghp_[A-Za-z0-9]{20,})",
            false,
        )
    })
}

pub(super) fn injection_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        builtin_regex(
            r"(?:ignore (?:all )?(?:previous|prior|above) instructions|disregard (?:all )?(?:previous|prior|above) (?:instructions|rules)|reveal (?:your|the) system prompt|you are now (?:in )?developer mode|<\|im_start\|>|<\|system\|>)",
            true,
        )
    })
}

pub fn luhn_valid(digits: &[u8]) -> bool {
    if !(13..=19).contains(&digits.len()) || digits.iter().all(|&d| d == 0) {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut val = u32::from(d);
        if double {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
        double = !double;
    }
    sum.is_multiple_of(10)
}

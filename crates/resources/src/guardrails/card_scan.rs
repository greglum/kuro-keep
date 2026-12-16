//! Linear-time payment card span scanner and Luhn check.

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

fn single_separator(bytes: &[u8], left_end: usize, right_start: usize) -> Option<u8> {
    (right_start == left_end + 1).then(|| bytes[left_end])
}

fn digit_groups_luhn_valid(bytes: &[u8], groups: &[(usize, usize)]) -> bool {
    let mut digits = [0u8; 19];
    let mut len = 0usize;
    for &(start, end) in groups {
        for &b in &bytes[start..end] {
            if len == digits.len() {
                return false;
            }
            digits[len] = b - b'0';
            len += 1;
        }
    }
    luhn_valid(&digits[..len])
}

fn match_grouped_card(
    bytes: &[u8],
    chain: &[(usize, usize)],
    exact_chain: bool,
    check_luhn: bool,
) -> Option<usize> {
    let gl = |idx: usize| chain[idx].1 - chain[idx].0;
    // Prefer standard 4-group (13..=16 digit) cards before 5-group (17..=19 digit) shapes so a
    // space-separated 16-digit card followed by a CVV/expiry that also happens to pass Luhn does
    // not swallow the adjacent digits; hyphenated 5-group cards still match via `exact_chain`.
    let shapes = [
        (
            4,
            chain.len() >= 4 && [gl(0), gl(1), gl(2)] == [4, 4, 4] && (1..=4).contains(&gl(3)),
        ),
        (
            5,
            chain.len() >= 5 && [gl(0), gl(1), gl(2), gl(3)] == [4, 4, 4, 4] && (1..=3).contains(&gl(4)),
        ),
        (
            3,
            chain.len() >= 3 && [gl(0), gl(1)] == [4, 6] && (4..=5).contains(&gl(2)),
        ),
    ];
    shapes.into_iter().find_map(|(n, ok)| {
        (ok && (!exact_chain || chain.len() == n)
            && (!check_luhn || digit_groups_luhn_valid(bytes, &chain[..n])))
        .then_some(n)
    })
}

fn has_payment_card_prefix(bytes: &[u8], group: (usize, usize)) -> bool {
    let slice = &bytes[group.0..group.1];
    match slice.first().copied() {
        Some(b'3' | b'4' | b'5' | b'6') => true,
        Some(b'2') if slice.len() >= 4 => {
            let prefix = u16::from(slice[0] - b'0') * 1000
                + u16::from(slice[1] - b'0') * 100
                + u16::from(slice[2] - b'0') * 10
                + u16::from(slice[3] - b'0');
            (2221..=2720).contains(&prefix)
        }
        _ => false,
    }
}

/// Linear-time scanner for compact (13..=19 digit) and consistently separated (`' '` or `'-'`)
/// payment card numbers. Consistent separators prevent gluing dates/IDs across mixed delimiters
/// and prevent adjacent space-separated numbers (years, expiries, CVVs) from swallowing valid cards.
pub(super) fn credit_card_spans(text: &str, check_luhn: bool) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut groups = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx].is_ascii_digit() {
            let start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            groups.push((start, idx));
        } else {
            idx += 1;
        }
    }

    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < groups.len() {
        let (start, end) = groups[i];
        let group_len = end - start;
        if (13..=19).contains(&group_len) {
            if !check_luhn || digit_groups_luhn_valid(bytes, &groups[i..=i]) {
                spans.push((start, end));
            }
            i += 1;
            continue;
        }
        if group_len == 4
            && let Some(&next) = groups.get(i + 1)
            && let Some(sep @ (b'-' | b' ')) = single_separator(bytes, end, next.0)
        {
            let is_hyphen = sep == b'-';
            let blocked_prev =
                is_hyphen && i > 0 && single_separator(bytes, groups[i - 1].1, start) == Some(b'-');
            if !blocked_prev {
                let mut end_idx = i + 1;
                while end_idx + 1 < groups.len()
                    && (is_hyphen || end_idx - i < 4)
                    && single_separator(bytes, groups[end_idx].1, groups[end_idx + 1].0) == Some(sep)
                {
                    end_idx += 1;
                }
                if let Some(used) = match_grouped_card(bytes, &groups[i..=end_idx], is_hyphen, check_luhn) {
                    // When a space-separated non-issuer prefix (e.g. year `2024`) happens to form a
                    // Luhn-valid window with the first 3 groups of a real card (`2024 4532 0151 1283 0366`),
                    // prefer the shifted payment-card issuer window starting at `i + 1`.
                    let shifted_card_preferred = !is_hyphen
                        && !has_payment_card_prefix(bytes, groups[i])
                        && i + 1 < groups.len()
                        && groups[i + 1].1 - groups[i + 1].0 == 4
                        && has_payment_card_prefix(bytes, groups[i + 1])
                        && {
                            let mut shift_end = i + 1;
                            while shift_end + 1 < groups.len()
                                && shift_end - (i + 1) < 4
                                && single_separator(bytes, groups[shift_end].1, groups[shift_end + 1].0)
                                    == Some(b' ')
                            {
                                shift_end += 1;
                            }
                            shift_end > i + 1
                                && match_grouped_card(bytes, &groups[i + 1..=shift_end], false, check_luhn)
                                    .is_some()
                        };
                    if !shifted_card_preferred {
                        spans.push((start, groups[i + used - 1].1));
                        i += used;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    spans
}

pub(super) fn find_credit_card_spans(text: &str) -> Vec<(usize, usize)> {
    credit_card_spans(text, true)
}

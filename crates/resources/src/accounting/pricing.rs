//! Token estimation and microdollar pricing for paid model reservations and settlements.

use crate::{
    config::Pricing,
    model::{GenerateRequest, TokenBreakdown},
};

/// Chat formatting adds tokens around each message and primes the reply. OpenAI's cookbook
/// ("How to count tokens with tiktoken", section 6) counts 3 per message plus its role (1 for
/// `user`, `system` or `assistant`), and 3 for the reply priming.
pub const TOKENS_PER_MESSAGE: i64 = 4;
pub const TOKENS_PER_REPLY: i64 = 3;

/// Tokens for plain text, an estimate shaped like a BPE pre-tokenizer, which splits letters from
/// digits and keeps digits in groups of at most three: each run of ASCII letters at four bytes a
/// token (at least one), each run of digits at three, extra spaces after the first at four,
/// every other ASCII byte (punctuation, newlines) and every byte of non-ASCII text as a token.
/// Byte-level BPE never yields more tokens than the text has bytes (tiktoken README), so the
/// byte-per-token classes are bounds; letter runs are not (a rare word can split finer), so
/// settled usage, not this estimate, is what an app pays.
pub fn text_tokens<'a>(texts: impl IntoIterator<Item = &'a str>) -> i64 {
    #[derive(PartialEq, Clone, Copy)]
    enum Run {
        Letters,
        Digits,
        Spaces,
        Other,
    }
    fn close(run: Option<Run>, len: usize) -> usize {
        match run {
            Some(Run::Letters) => len.div_ceil(4),
            Some(Run::Digits) => len.div_ceil(3),
            Some(Run::Spaces) => (len - 1).div_ceil(4),
            Some(Run::Other) | None => 0,
        }
    }
    let mut total = 0usize;
    for text in texts {
        let (mut run, mut len) = (None, 0usize);
        for b in text.bytes() {
            let class = if b.is_ascii_alphabetic() {
                Run::Letters
            } else if b.is_ascii_digit() {
                Run::Digits
            } else if b == b' ' {
                Run::Spaces
            } else {
                Run::Other
            };
            if class == Run::Other {
                total = total.saturating_add(close(run, len)).saturating_add(1);
                (run, len) = (None, 0);
            } else if run == Some(class) {
                len += 1;
            } else {
                total = total.saturating_add(close(run, len));
                (run, len) = (Some(class), 1);
            }
        }
        total = total.saturating_add(close(run, len));
    }
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// Tokens for a chat request: each message's text and overhead, plus the reply priming.
pub fn chat_tokens<'a>(messages: impl IntoIterator<Item = &'a str>) -> i64 {
    messages
        .into_iter()
        .map(|m| text_tokens([m]).saturating_add(TOKENS_PER_MESSAGE))
        .fold(TOKENS_PER_REPLY, i64::saturating_add)
}

/// The most input tokens a text can bill: byte-level BPE never yields more tokens than the text
/// has bytes (tiktoken README). Holds a call that ends without reported usage.
pub fn text_bound<'a>(texts: impl IntoIterator<Item = &'a str>) -> i64 {
    texts
        .into_iter()
        .map(|t| i64::try_from(t.len()).unwrap_or(i64::MAX))
        .fold(0, i64::saturating_add)
}

/// `text_bound` for a chat request as sent: each message (the system instruction is one) with
/// its overhead, the reply priming and a decision's response schema, counted as `chat_tokens`
/// and `paid::reserve_in` count them.
pub fn request_input_bound(req: &GenerateRequest) -> i64 {
    let messages = req
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .chain(req.system.as_deref())
        .map(|m| text_bound([m]).saturating_add(TOKENS_PER_MESSAGE))
        .fold(TOKENS_PER_REPLY, i64::saturating_add);
    let schema = req
        .response_schema
        .as_ref()
        .map_or(0, |s| text_bound([s.schema.to_string().as_str()]));
    messages.saturating_add(schema)
}

pub fn estimate_tokens(input_tokens: i64, max_tokens: u32) -> i64 {
    input_tokens.saturating_add(i64::from(max_tokens))
}

/// Worst-case reservation and unresolved-hold price: prices input at the highest configured input
/// rate (standard, cache read, or cache write) and output at the highest configured output rate
/// (standard or reasoning), rounded up to whole microdollars.
pub fn reservation_cost_micros(p: &Pricing, input: i64, output: i64) -> i64 {
    let input_rate = p
        .input_micros_per_mtok
        .max(p.cache_write_micros_per_mtok.unwrap_or(0))
        .max(p.cache_read_micros_per_mtok.unwrap_or(0));
    let output_rate = p
        .output_micros_per_mtok
        .max(p.reasoning_micros_per_mtok.unwrap_or(0));
    let micros = i128::from(input.max(0)) * i128::from(input_rate)
        + i128::from(output.max(0)) * i128::from(output_rate);
    i64::try_from((micros + 999_999) / 1_000_000).unwrap_or(i64::MAX)
}

/// Settled price using provider-reported cache-read, cache-write, and reasoning token subsets.
/// Invalid provider breakdowns that exceed total input or output are clamped (preferring the
/// cache-write bucket first) so a malformed report can never produce negative tokens.
pub fn settled_cost_micros(p: &Pricing, input: i64, output: i64, breakdown: TokenBreakdown) -> i64 {
    let input = input.max(0);
    let output = output.max(0);
    let cache_write = breakdown.cache_write.max(0).min(input);
    let cache_read = breakdown.cache_read.max(0).min(input - cache_write);
    let uncached_input = input - cache_write - cache_read;
    let reasoning = breakdown.reasoning.max(0).min(output);
    let standard_output = output - reasoning;

    let r_in = i128::from(p.input_micros_per_mtok);
    let r_out = i128::from(p.output_micros_per_mtok);
    let r_cache_read = i128::from(p.cache_read_micros_per_mtok.unwrap_or(p.input_micros_per_mtok));
    let r_cache_write = i128::from(p.cache_write_micros_per_mtok.unwrap_or(p.input_micros_per_mtok));
    let r_reasoning = i128::from(p.reasoning_micros_per_mtok.unwrap_or(p.output_micros_per_mtok));

    let micros = i128::from(uncached_input) * r_in
        + i128::from(cache_read) * r_cache_read
        + i128::from(cache_write) * r_cache_write
        + i128::from(standard_output) * r_out
        + i128::from(reasoning) * r_reasoning;
    i64::try_from((micros + 999_999) / 1_000_000).unwrap_or(i64::MAX)
}

pub fn cost_micros(p: &Pricing, input: i64, output: i64) -> i64 {
    settled_cost_micros(p, input, output, TokenBreakdown::default())
}

#[cfg(test)]
mod tests {
    use super::{
        Pricing, TokenBreakdown, chat_tokens, cost_micros, reservation_cost_micros, settled_cost_micros,
        text_tokens,
    };

    #[test]
    fn estimates_never_fall_below_one_token_per_non_word_character() {
        assert_eq!(text_tokens(["hello world"]), 4);
        assert_eq!(text_tokens(["a1a1a1"]), 6, "letters and digits split apart");
        assert_eq!(text_tokens(["a b c"]), 3, "one letter after each space");
        assert_eq!(text_tokens(["1234567"]), 3, "digits in groups of three");
        assert_eq!(text_tokens(["{\"a\":1}"]), 7, "punctuation counts a token each");
        let cjk = "東京都の天気は晴れです";
        assert!(text_tokens([cjk]) >= cjk.chars().count() as i64);
        assert!(text_tokens(["🙂🙂"]) >= 2);
        assert_eq!(
            chat_tokens(["hello world"]),
            4 + 4 + 3,
            "message overhead and reply priming"
        );
    }

    #[test]
    fn cache_and_reasoning_pricing_reserves_conservatively_and_settles_accurately() {
        let pricing = Pricing {
            input_micros_per_mtok: 3_000_000,
            output_micros_per_mtok: 15_000_000,
            cache_read_micros_per_mtok: Some(300_000),
            cache_write_micros_per_mtok: Some(3_750_000),
            reasoning_micros_per_mtok: Some(20_000_000),
        };
        assert_eq!(
            reservation_cost_micros(&pricing, 1_000_000, 1_000_000),
            23_750_000
        );
        assert_eq!(cost_micros(&pricing, 1_000_000, 1_000_000), 18_000_000);
        let settled = settled_cost_micros(
            &pricing,
            1_000_000,
            1_000_000,
            TokenBreakdown {
                cache_read: 800_000,
                cache_write: 100_000,
                reasoning: 400_000,
            },
        );
        assert_eq!(settled, 17_915_000);
        let clamped = settled_cost_micros(
            &pricing,
            1_000_000,
            500_000,
            TokenBreakdown {
                cache_read: 900_000,
                cache_write: 900_000,
                reasoning: 900_000,
            },
        );
        assert_eq!(clamped, 13_405_000);
    }
}

//! Token estimation and microdollar pricing for paid model reservations and settlements.

use std::collections::HashMap;
use std::io::{self, Write};

use crate::{
    config::Pricing,
    model::{
        GenerateRequest, Message, ResponseFormat, ResponseSchema, TokenBreakdown, ToolChoice, ToolDefinition,
    },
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
    // Keep the aggregate bounded by the byte count type on every target.
    texts
        .into_iter()
        .map(TokenCounter::str)
        .fold(0, i64::saturating_add)
        .min(i64::try_from(usize::MAX).unwrap_or(i64::MAX))
}

#[derive(PartialEq, Clone, Copy)]
enum Run {
    Letters,
    Digits,
    Spaces,
    Other,
}

#[derive(Default)]
struct TokenCounter {
    run: Option<Run>,
    len: usize,
    total: usize,
}

impl TokenCounter {
    fn close(run: Option<Run>, len: usize) -> usize {
        match run {
            Some(Run::Letters) => len.div_ceil(4),
            Some(Run::Digits) => len.div_ceil(3),
            Some(Run::Spaces) => len.saturating_sub(1).div_ceil(4),
            Some(Run::Other) | None => 0,
        }
    }
}

impl Write for TokenCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (mut run, mut len, mut total) = (self.run, self.len, self.total);
        for &b in buf {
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
                total = total.saturating_add(Self::close(run, len)).saturating_add(1);
                (run, len) = (None, 0);
            } else if run == Some(class) {
                len = len.saturating_add(1);
            } else {
                total = total.saturating_add(Self::close(run, len));
                (run, len) = (Some(class), 1);
            }
        }
        *self = Self { run, len, total };
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct ByteCounter {
    len: usize,
}

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.len = self.len.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

trait Measure: Write + Default {
    fn str(text: &str) -> i64;
    fn finish(self) -> i64;

    fn json<T: serde::Serialize>(value: &T) -> i64 {
        let mut counter = Self::default();
        // On serialization failure, use the maximum so a partial count cannot underbill.
        serde_json::to_writer(&mut counter, value).map_or(i64::MAX, |()| counter.finish())
    }
}

impl Measure for TokenCounter {
    fn str(text: &str) -> i64 {
        let mut counter = Self::default();
        counter
            .write_all(text.as_bytes())
            .map_or(i64::MAX, |()| counter.finish())
    }

    fn finish(self) -> i64 {
        let total = self.total.saturating_add(Self::close(self.run, self.len));
        i64::try_from(total).unwrap_or(i64::MAX)
    }
}

impl Measure for ByteCounter {
    fn str(text: &str) -> i64 {
        text_bound([text])
    }

    fn finish(self) -> i64 {
        i64::try_from(self.len).unwrap_or(i64::MAX)
    }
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

/// Shared input token counter for chat requests with optional tools, tool calls, tool results,
/// thought signatures, and named `tool_choice`. `M` counts estimated tokens or a byte upper bound.
fn count_chat_input<M: Measure>(
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolDefinition],
    tool_choice: Option<&ToolChoice>,
) -> i64 {
    let mut id_to_name: HashMap<&str, &str> = HashMap::new();
    let mut total = messages
        .iter()
        .map(|m| m.content.as_str())
        .chain(system)
        .map(|s| M::str(s).saturating_add(TOKENS_PER_MESSAGE))
        .fold(TOKENS_PER_REPLY, i64::saturating_add);
    for m in messages {
        for tc in &m.tool_calls {
            id_to_name.insert(tc.id.as_str(), tc.name.as_str());
            total = total
                .saturating_add(M::str(&tc.id))
                .saturating_add(M::str(&tc.name))
                .saturating_add(M::str(&tc.arguments))
                .saturating_add(tc.thought_signature.as_deref().map_or(0, M::str))
                .saturating_add(TOKENS_PER_MESSAGE);
        }
        if let Some(id) = &m.tool_call_id {
            total = total
                .saturating_add(M::str(id))
                .saturating_add(TOKENS_PER_MESSAGE);
            let resolved_name = m
                .tool_name
                .as_deref()
                .or_else(|| id_to_name.get(id.as_str()).copied());
            if let Some(name) = resolved_name {
                total = total.saturating_add(M::str(name));
            }
        }
    }
    for t in tools {
        total = total
            .saturating_add(M::str(&t.name))
            .saturating_add(t.description.as_deref().map_or(0, M::str))
            .saturating_add(M::json(&t.parameters))
            .saturating_add(TOKENS_PER_MESSAGE);
    }
    if let Some(choice) = tool_choice {
        total = total.saturating_add(TOKENS_PER_MESSAGE);
        if let ToolChoice::Named { name } = choice {
            total = total.saturating_add(M::str(name));
        }
    }
    total
}

#[derive(serde::Serialize)]
struct JsonSchemaWire<'a> {
    json_schema: &'a ResponseSchema,
    #[serde(rename = "type")]
    kind: &'static str,
}

fn response_format_tokens<M: Measure>(fmt: Option<&ResponseFormat>) -> i64 {
    let tokens = match fmt {
        None => return 0,
        Some(ResponseFormat::JsonObject) => M::str(r#"{"type":"json_object"}"#),
        Some(ResponseFormat::JsonSchema(rs)) => M::json(&JsonSchemaWire {
            json_schema: rs,
            kind: "json_schema",
        }),
    };
    tokens.saturating_add(TOKENS_PER_MESSAGE)
}

/// Estimated input tokens for a chat request including system, messages, tool definitions,
/// assistant tool calls, tool results (including resolved function names), `tool_choice`, and
/// any `response_format` schema.
pub fn chat_input_tokens(
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolDefinition],
    tool_choice: Option<&ToolChoice>,
    response_format: Option<&ResponseFormat>,
) -> i64 {
    count_chat_input::<TokenCounter>(system, messages, tools, tool_choice)
        .saturating_add(response_format_tokens::<TokenCounter>(response_format))
}

/// `text_bound` for a chat request as sent: each message (the system instruction is one) with
/// its overhead, assistant tool calls, tool results (with repeated function names), serialized
/// tool definitions, named `tool_choice`, reply priming and any structured output schema.
pub fn request_input_bound(req: &GenerateRequest) -> i64 {
    let total = count_chat_input::<ByteCounter>(
        req.system.as_deref(),
        &req.messages,
        &req.tools,
        req.tool_choice.as_ref(),
    );
    let schema = response_format_tokens::<ByteCounter>(req.response_format.as_ref());
    total.saturating_add(schema)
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
    rounded_cost(&[(input.max(0), input_rate), (output.max(0), output_rate)])
}

// Sum at full precision and round once across all token classes.
fn rounded_cost(classes: &[(i64, i64)]) -> i64 {
    let micros = classes.iter().fold(0_i128, |sum, &(tokens, rate)| {
        sum.saturating_add(i128::from(tokens).saturating_mul(i128::from(rate)))
    });
    i64::try_from(micros.saturating_add(999_999) / 1_000_000).unwrap_or(i64::MAX)
}

/// Settled price using provider-reported cache-read, cache-write, and reasoning token subsets.
/// Invalid provider breakdowns that exceed total input or output are clamped (preferring the
/// cache-write bucket first) so a malformed report can never produce negative tokens.
pub fn settled_cost_micros(p: &Pricing, input: i64, output: i64, breakdown: TokenBreakdown) -> i64 {
    let input = input.max(0);
    let output = output.max(0);
    let clamped = breakdown.clamp_to_totals(input, output);
    let cache_write = clamped.cache_write.unwrap_or(0);
    let cache_read = clamped.cache_read.unwrap_or(0);
    let uncached_input = input.saturating_sub(cache_write).saturating_sub(cache_read);
    let reasoning = clamped.reasoning.unwrap_or(0);
    let standard_output = output.saturating_sub(reasoning);

    rounded_cost(&[
        (uncached_input, p.input_micros_per_mtok),
        (
            cache_read,
            p.cache_read_micros_per_mtok.unwrap_or(p.input_micros_per_mtok),
        ),
        (
            cache_write,
            p.cache_write_micros_per_mtok.unwrap_or(p.input_micros_per_mtok),
        ),
        (standard_output, p.output_micros_per_mtok),
        (
            reasoning,
            p.reasoning_micros_per_mtok.unwrap_or(p.output_micros_per_mtok),
        ),
    ])
}

pub fn cost_micros(p: &Pricing, input: i64, output: i64) -> i64 {
    settled_cost_micros(p, input, output, TokenBreakdown::default())
}

#[cfg(test)]
#[path = "pricing_tests.rs"]
mod tests;

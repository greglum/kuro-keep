//! Capability checks for `/v1/chat/completions` `response_format` structured outputs.
//! Fails closed with `400 unsupported_capability` (via OpenAI error mapping) whenever the selected
//! provider/preset cannot faithfully enforce the requested format or schema constraints.

use kernel::{ApiError, ApiResult, Code};

use super::Shape;
use crate::{
    connection::{Preset, Protocol},
    decide::provider_schema,
    model::ResponseFormat,
};

/// Verify `shape` can faithfully enforce `response_format` before admission/dispatch.
/// Unlike `model.decide`, `/v1/chat/completions` does not run a local schema-rejection gate on
/// raw model answers, so unverified presets (Azure API-version variance, Ollama `strict: true`,
/// and `Shape::Fixture` which emits plain text) fail closed here.
pub fn check_response_format(shape: Shape, fmt: Option<&ResponseFormat>) -> ApiResult<()> {
    let Some(fmt) = fmt else {
        return Ok(());
    };
    let (supported, supports_strict, is_gemini) = match shape {
        Shape::Connection {
            protocol: Protocol::OpenaiCompatible,
            preset: Some(Preset::Openai | Preset::Vllm),
        } => (true, true, false),
        Shape::Connection {
            protocol: Protocol::OpenaiCompatible,
            preset: Some(Preset::Ollama),
        } => (true, false, false),
        Shape::Connection {
            protocol: Protocol::Gemini,
            ..
        } => (true, false, true),
        // Fixture emits plain text, Azure depends on deployment API version, and Anthropic,
        // Cohere, Bedrock, and unlisted OpenAI-compatible presets are unverified for chat formats.
        _ => (false, false, false),
    };
    if !supported {
        return Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "This model provider does not support response_format structured outputs.",
        )
        .field("/response_format"));
    }
    let ResponseFormat::JsonSchema(rs) = fmt else {
        return Ok(());
    };
    if rs.strict && !supports_strict {
        return Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "This model provider does not support strict mode on response_format; set strict to false or omit it.",
        )
        .field("/response_format"));
    }
    if provider_schema::has_max_length(&rs.schema) {
        return Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "Provider structured output does not enforce maxLength; remove maxLength or use model.decide.",
        )
        .field("/response_format"));
    }
    if is_gemini && provider_schema::has_non_scalar_enum(&rs.schema) {
        return Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "Gemini structured output supports enum only on string, number, and integer nodes.",
        )
        .field("/response_format"));
    }
    Ok(())
}

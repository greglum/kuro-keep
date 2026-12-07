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

/// Verify provider-specific sampling parameter bounds and combinations before reservation/dispatch
/// so unsupported ranges never trigger upstream 4xx ambiguity or trip circuit breakers.
pub fn check_sampling(
    shape: Shape,
    sampling: &crate::model::sampling::SamplingParams,
    options: Option<&super::ProviderOptions>,
) -> ApiResult<()> {
    if sampling.is_unset() {
        return Ok(());
    }
    match shape {
        Shape::Connection {
            protocol: Protocol::Anthropic,
            ..
        } => {
            if sampling.temperature.is_some_and(|t| t > 1.0) {
                return Err(ApiError::with_message(
                    Code::UnsupportedCapability,
                    "Anthropic temperature must be between 0.0 and 1.0.",
                )
                .field("temperature"));
            }
            let thinking_on = options
                .and_then(|o| o.anthropic.as_ref())
                .and_then(|a| a.thinking.as_ref())
                .is_some_and(|t| matches!(t, super::Thinking::Enabled { .. } | super::Thinking::Adaptive {}));
            if thinking_on {
                if sampling
                    .temperature
                    .is_some_and(|t| (t - 1.0).abs() > f32::EPSILON)
                {
                    return Err(ApiError::with_message(
                        Code::UnsupportedCapability,
                        "Anthropic thinking requires temperature to be omitted or 1.0.",
                    )
                    .field("temperature"));
                }
                if sampling.top_p.is_some() {
                    return Err(ApiError::with_message(
                        Code::UnsupportedCapability,
                        "Anthropic thinking does not accept top_p.",
                    )
                    .field("top_p"));
                }
            }
        }
        Shape::Bedrock
        | Shape::Connection {
            protocol: Protocol::Bedrock,
            ..
        } if sampling.temperature.is_some_and(|t| t > 1.0) => {
            return Err(ApiError::with_message(
                Code::UnsupportedCapability,
                "Bedrock temperature must be between 0.0 and 1.0.",
            )
            .field("temperature"));
        }
        Shape::Connection {
            protocol: Protocol::Cohere,
            ..
        } if sampling.top_p.is_some_and(|p| !(0.01..=0.99).contains(&p)) => {
            return Err(ApiError::with_message(
                Code::UnsupportedCapability,
                "Cohere top_p must be between 0.01 and 0.99.",
            )
            .field("top_p"));
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        capabilities::{ProviderOptions, Thinking, provider_options::AnthropicOptions},
        model::sampling::SamplingParams,
    };

    #[test]
    fn check_sampling_enforces_provider_ranges_and_thinking_rules() {
        let high_temp = SamplingParams {
            temperature: Some(1.5),
            ..Default::default()
        };
        let anthropic = Shape::Connection {
            protocol: Protocol::Anthropic,
            preset: None,
        };
        let bedrock = Shape::Bedrock;
        let openai = Shape::Connection {
            protocol: Protocol::OpenaiCompatible,
            preset: Some(Preset::Openai),
        };
        assert_eq!(
            check_sampling(anthropic, &high_temp, None)
                .expect_err("anthropic high temp")
                .code,
            Code::UnsupportedCapability
        );
        assert_eq!(
            check_sampling(bedrock, &high_temp, None)
                .expect_err("bedrock high temp")
                .code,
            Code::UnsupportedCapability
        );
        assert!(check_sampling(openai, &high_temp, None).is_ok());

        let thinking = ProviderOptions {
            anthropic: Some(AnthropicOptions {
                thinking: Some(Thinking::Enabled { budget_tokens: 1024 }),
            }),
            ..Default::default()
        };
        assert!(
            check_sampling(
                anthropic,
                &SamplingParams {
                    temperature: Some(0.5),
                    ..Default::default()
                },
                Some(&thinking),
            )
            .is_err()
        );
        assert!(
            check_sampling(
                anthropic,
                &SamplingParams {
                    top_p: Some(0.9),
                    ..Default::default()
                },
                Some(&thinking),
            )
            .is_err()
        );
        assert!(
            check_sampling(
                anthropic,
                &SamplingParams {
                    temperature: Some(1.0),
                    ..Default::default()
                },
                Some(&thinking),
            )
            .is_ok()
        );

        let cohere = Shape::Connection {
            protocol: Protocol::Cohere,
            preset: None,
        };
        assert!(
            check_sampling(
                cohere,
                &SamplingParams {
                    top_p: Some(0.0),
                    ..Default::default()
                },
                None,
            )
            .is_err()
        );
        assert!(
            check_sampling(
                cohere,
                &SamplingParams {
                    top_p: Some(1.0),
                    ..Default::default()
                },
                None,
            )
            .is_err()
        );
        assert!(
            check_sampling(
                cohere,
                &SamplingParams {
                    top_p: Some(0.5),
                    ..Default::default()
                },
                None,
            )
            .is_ok()
        );
    }
}

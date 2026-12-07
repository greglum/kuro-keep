//! Optional sampling parameters shared by gateway parsers and provider adapters.
//!
//! Absent temperature, top_p, and stop stay out of idempotency hashes so a retry of a
//! legacy body still matches the hash computed before these fields existed.

use kernel::{ApiError, ApiResult};
use serde_json::{Value, json};

pub const MAX_STOP: usize = 4;
pub const MAX_STOP_BYTES: usize = 128;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SamplingParams {
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub stop: Vec<String>,
}

impl SamplingParams {
    pub fn is_unset(&self) -> bool {
        self.temperature.is_none() && self.top_p.is_none() && self.stop.is_empty()
    }

    /// Parse optional `temperature`, `top_p`, and `stop` values from a gateway request body.
    pub fn parse(
        temperature: Option<Value>,
        top_p: Option<Value>,
        stop: Option<Value>,
        stop_field: &'static str,
    ) -> ApiResult<Self> {
        Ok(Self {
            temperature: parse_temperature(temperature)?,
            top_p: parse_top_p(top_p)?,
            stop: parse_stop(stop, stop_field)?,
        })
    }
}

pub fn parse_temperature(raw: Option<Value>) -> ApiResult<Option<f32>> {
    parse_unit(raw, 0.0, 2.0, "temperature")
}

pub fn parse_top_p(raw: Option<Value>) -> ApiResult<Option<f32>> {
    parse_unit(raw, 0.0, 1.0, "top_p")
}

pub fn parse_stop(raw: Option<Value>, field: &'static str) -> ApiResult<Vec<String>> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = match raw {
        Value::String(s) => vec![s],
        Value::Array(values) => {
            let mut out = Vec::with_capacity(values.len());
            for item in values {
                match item {
                    Value::String(s) => out.push(s),
                    _ => {
                        return Err(
                            ApiError::validation(format!("{field} entries must be strings.")).field(field)
                        );
                    }
                }
            }
            out
        }
        _ => {
            return Err(
                ApiError::validation(format!("{field} must be a string or an array of strings."))
                    .field(field),
            );
        }
    };
    if items.len() > MAX_STOP {
        return Err(
            ApiError::validation(format!("{field} accepts at most {MAX_STOP} strings.")).field(field),
        );
    }
    for item in &items {
        if item.is_empty() || item.len() > MAX_STOP_BYTES {
            return Err(ApiError::validation(format!(
                "{field} entries must be non-empty and at most {MAX_STOP_BYTES} bytes."
            ))
            .field(field));
        }
    }
    Ok(items)
}

/// Keep `legacy` byte-identical when sampling is unset. When any field is set, append
/// temperature, top_p, and stop to that JSON array.
pub fn merge_hash(legacy: Vec<u8>, sampling: &SamplingParams) -> ApiResult<Vec<u8>> {
    if sampling.is_unset() {
        return Ok(legacy);
    }
    let mut value: Value = serde_json::from_slice(&legacy).map_err(ApiError::internal)?;
    let Some(arr) = value.as_array_mut() else {
        return Err(ApiError::internal("idempotency hash was not a JSON array"));
    };
    arr.push(serde_json::to_value(sampling.temperature).map_err(ApiError::internal)?);
    arr.push(serde_json::to_value(sampling.top_p).map_err(ApiError::internal)?);
    arr.push(serde_json::to_value(&sampling.stop).map_err(ApiError::internal)?);
    serde_json::to_vec(&value).map_err(ApiError::internal)
}

pub fn apply_flat(body: &mut Value, sampling: &SamplingParams, temperature: &str, top_p: &str, stop: &str) {
    if let Some(value) = sampling.temperature {
        body[temperature] = json!(value);
    }
    if let Some(value) = sampling.top_p {
        body[top_p] = json!(value);
    }
    if !sampling.stop.is_empty() {
        body[stop] = json!(sampling.stop);
    }
}

fn parse_unit(raw: Option<Value>, min: f32, max: f32, field: &'static str) -> ApiResult<Option<f32>> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(number) = raw.as_f64() else {
        return Err(ApiError::validation(format!("{field} must be a finite number.")).field(field));
    };
    if !number.is_finite() || number < f64::from(min) || number > f64::from(max) {
        return Err(
            ApiError::validation(format!("{field} must be a finite number from {min} to {max}."))
                .field(field),
        );
    }
    let value = number as f32;
    if !value.is_finite() {
        return Err(
            ApiError::validation(format!("{field} must be a finite number from {min} to {max}."))
                .field(field),
        );
    }
    let value = if value == 0.0 { 0.0 } else { value };
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_sampling_preserves_legacy_hash_bytes() {
        let legacy = serde_json::to_vec(&("model", 16u32, false)).expect("json");
        let merged = merge_hash(legacy.clone(), &SamplingParams::default()).expect("hash");
        assert_eq!(merged, legacy);
    }

    #[test]
    fn set_sampling_appends_temperature_top_p_and_stop() {
        let legacy = serde_json::to_vec(&("model", 16u32)).expect("json");
        let sampling = SamplingParams {
            temperature: Some(0.5),
            top_p: None,
            stop: vec!["END".into()],
        };
        let merged = merge_hash(legacy, &sampling).expect("hash");
        let value: Value = serde_json::from_slice(&merged).expect("json");
        assert_eq!(value[0], "model");
        assert_eq!(value[1], 16);
        assert_eq!(value[2], 0.5);
        assert!(value[3].is_null());
        assert_eq!(value[4], json!(["END"]));
    }

    #[test]
    fn rejects_out_of_range_sampling_and_long_stops() {
        assert!(parse_temperature(Some(json!(2.5))).is_err());
        assert!(parse_temperature(Some(json!(-0.1))).is_err());
        assert!(parse_top_p(Some(json!(1.1))).is_err());
        assert_eq!(parse_temperature(Some(json!(0.0))).expect("temp"), Some(0.0));
        assert!(
            parse_temperature(Some(json!(-0.0)))
                .expect("neg zero")
                .expect("some")
                .is_sign_positive()
        );
        assert!(parse_stop(Some(json!("")), "stop").is_err());
        assert!(parse_stop(Some(json!(["a", "b", "c", "d", "e"])), "stop").is_err());
        assert!(parse_stop(Some(json!("x".repeat(129))), "stop").is_err());
        assert_eq!(
            parse_stop(Some(json!("END")), "stop").expect("stop"),
            vec!["END".to_owned()]
        );
    }

    #[test]
    fn unset_inputs_preserve_hash_bytes_and_each_field_diverges() {
        let legacy = serde_json::to_vec(&("model", 16u32, false)).expect("json");
        for (temp, top_p, stop) in [
            (None, None, None),
            (Some(Value::Null), Some(Value::Null), Some(Value::Null)),
            (Some(Value::Null), Some(Value::Null), Some(json!([]))),
        ] {
            let parsed = SamplingParams::parse(temp, top_p, stop, "stop").expect("parse");
            assert!(parsed.is_unset());
            assert_eq!(merge_hash(legacy.clone(), &parsed).expect("hash"), legacy);
        }

        let only_temp = merge_hash(
            legacy.clone(),
            &SamplingParams {
                temperature: Some(0.0),
                ..Default::default()
            },
        )
        .expect("hash");
        let only_top_p = merge_hash(
            legacy.clone(),
            &SamplingParams {
                top_p: Some(0.5),
                ..Default::default()
            },
        )
        .expect("hash");
        let only_stop = merge_hash(
            legacy.clone(),
            &SamplingParams {
                stop: vec!["END".into()],
                ..Default::default()
            },
        )
        .expect("hash");

        for mutated in [&only_temp, &only_top_p, &only_stop] {
            assert_ne!(mutated, &legacy);
        }
        assert_ne!(only_temp, only_top_p);
        assert_ne!(only_temp, only_stop);
        assert_ne!(only_top_p, only_stop);
    }

    #[test]
    fn neg_zero_top_p_and_multibyte_utf8_stop_byte_bounds() {
        let zero = parse_top_p(Some(json!(-0.0)))
            .expect("neg zero top_p")
            .expect("some");
        assert!(zero == 0.0 && zero.is_sign_positive());

        let exact_utf8 = "é".repeat(64);
        assert_eq!(exact_utf8.len(), MAX_STOP_BYTES);
        assert_eq!(
            parse_stop(Some(json!(exact_utf8)), "stop_sequences").expect("128 UTF-8 bytes"),
            vec![exact_utf8]
        );

        let too_long_2byte = format!("{}a", "é".repeat(64));
        assert_eq!(too_long_2byte.len(), MAX_STOP_BYTES + 1);
        assert!(parse_stop(Some(json!(too_long_2byte)), "stop_sequences").is_err());

        let too_long_4byte = format!("{}a", "🦀".repeat(32));
        assert_eq!(too_long_4byte.len(), MAX_STOP_BYTES + 1);
        assert!(parse_stop(Some(json!(too_long_4byte)), "stop_sequences").is_err());
    }

    fn sample_request(sampling: SamplingParams) -> super::super::GenerateRequest {
        super::super::GenerateRequest {
            model: "test-model".into(),
            system: None,
            messages: vec![super::super::Message::text(super::super::Role::User, "hi")],
            max_tokens: 16,
            request_hash: "req-hash".into(),
            response_format: None,
            provider_options: None,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            trace: None,
            cache: super::super::cache::CacheBreakpoints::default(),
            sampling,
        }
    }

    #[test]
    fn adapters_place_and_omit_sampling_wire_keys() {
        let unset = sample_request(SamplingParams::default());
        let openai_unset = super::super::openai::chat_body(&unset, false, false);
        let anthropic_unset = super::super::anthropic::body(&unset).expect("anthropic");
        let gemini_unset = super::super::gemini::body(&unset).expect("gemini");
        let cohere_unset = super::super::cohere::chat_body(&unset);
        let bedrock_unset = super::super::bedrock::inference_config(&unset, 16);

        for k in ["temperature", "top_p", "stop"] {
            assert!(openai_unset.get(k).is_none(), "openai unset had {k}");
        }
        for k in ["temperature", "top_p", "stop_sequences"] {
            assert!(anthropic_unset.get(k).is_none(), "anthropic unset had {k}");
        }
        for k in ["temperature", "topP", "stopSequences"] {
            assert!(
                gemini_unset["generationConfig"].get(k).is_none(),
                "gemini unset had {k}"
            );
        }
        for k in ["temperature", "p", "stop_sequences"] {
            assert!(cohere_unset.get(k).is_none(), "cohere unset had {k}");
        }
        assert!(bedrock_unset.temperature().is_none());
        assert!(bedrock_unset.top_p().is_none());
        assert!(bedrock_unset.stop_sequences().is_empty());

        let set = sample_request(SamplingParams {
            temperature: Some(0.5),
            top_p: Some(0.75),
            stop: vec!["STOP".into()],
        });
        let mut flat = json!({});
        apply_flat(&mut flat, &set.sampling, "t", "p", "s");
        assert_eq!(flat, json!({ "t": 0.5, "p": 0.75, "s": ["STOP"] }));

        let openai_set = super::super::openai::chat_body(&set, false, false);
        assert_eq!(openai_set["temperature"], 0.5);
        assert_eq!(openai_set["top_p"], 0.75);
        assert_eq!(openai_set["stop"], json!(["STOP"]));

        let anthropic_set = super::super::anthropic::body(&set).expect("anthropic");
        assert_eq!(anthropic_set["temperature"], 0.5);
        assert_eq!(anthropic_set["top_p"], 0.75);
        assert_eq!(anthropic_set["stop_sequences"], json!(["STOP"]));

        let gemini_set = super::super::gemini::body(&set).expect("gemini");
        assert_eq!(gemini_set["generationConfig"]["temperature"], 0.5);
        assert_eq!(gemini_set["generationConfig"]["topP"], 0.75);
        assert_eq!(gemini_set["generationConfig"]["stopSequences"], json!(["STOP"]));

        let cohere_set = super::super::cohere::chat_body(&set);
        assert_eq!(cohere_set["temperature"], 0.5);
        assert_eq!(cohere_set["p"], 0.75);
        assert_eq!(cohere_set["stop_sequences"], json!(["STOP"]));

        let bedrock_set = super::super::bedrock::inference_config(&set, 16);
        assert_eq!(bedrock_set.temperature(), Some(0.5));
        assert_eq!(bedrock_set.top_p(), Some(0.75));
        assert_eq!(bedrock_set.stop_sequences(), &["STOP".to_owned()]);
    }
}

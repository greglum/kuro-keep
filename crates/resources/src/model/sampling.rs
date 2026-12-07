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

pub fn apply_under(
    body: &mut Value,
    sampling: &SamplingParams,
    parent: &str,
    temperature: &str,
    top_p: &str,
    stop: &str,
) {
    if let Some(value) = sampling.temperature {
        body[parent][temperature] = json!(value);
    }
    if let Some(value) = sampling.top_p {
        body[parent][top_p] = json!(value);
    }
    if !sampling.stop.is_empty() {
        body[parent][stop] = json!(sampling.stop);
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
}

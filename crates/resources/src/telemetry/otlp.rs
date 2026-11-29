//! OTLP/HTTP JSON (`application/json`) trace and metric encoders per OTel protobuf JSON rules.

use kernel::trace_context::TraceContext;
use serde_json::{Value, json};

use super::histograms::{ExplicitHistogram, MetricSnapshot};

/// Span attribute value serialized as OTLP `AnyValue`.
#[derive(Debug, Clone)]
pub enum AttrValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    StrArray(Vec<String>),
}

/// Completed telemetry span queued for background OTLP batch export.
#[derive(Debug, Clone)]
pub struct SpanRecord {
    pub trace: TraceContext,
    pub name: String,
    /// `1` = `SPAN_KIND_INTERNAL`, `2` = `SPAN_KIND_SERVER`, `3` = `SPAN_KIND_CLIENT`.
    pub kind: u8,
    pub start_unix_nano: u128,
    pub end_unix_nano: u128,
    pub attributes: Vec<(String, AttrValue)>,
    pub error_code: Option<&'static str>,
}

impl SpanRecord {
    /// Conservative in-memory byte estimate used to bound the background OTLP span queue.
    pub fn approx_bytes(&self) -> usize {
        let ts = self.trace.tracestate.as_ref().map_or(0, String::len);
        let attrs: usize = self
            .attributes
            .iter()
            .map(|(k, v)| {
                let val_bytes = match v {
                    AttrValue::Str(s) => s.len(),
                    AttrValue::Int(_) | AttrValue::Float(_) | AttrValue::Bool(_) => 8,
                    AttrValue::StrArray(items) => items.iter().map(String::len).sum(),
                };
                k.len().saturating_add(val_bytes).saturating_add(32)
            })
            .sum();
        std::mem::size_of::<Self>()
            .saturating_add(self.name.len())
            .saturating_add(ts)
            .saturating_add(attrs)
    }
}

fn encode_resource(resource_attrs: &[(String, String)]) -> Value {
    let attrs: Vec<Value> = resource_attrs.iter().map(|(k, v)| kv_str(k, v)).collect();
    json!({ "attributes": attrs })
}

fn encode_scope() -> Value {
    json!({
        "name": "kurokeep",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn kv_str(key: &str, val: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": val } })
}

fn encode_attr((key, val): &(String, AttrValue)) -> Value {
    let v = match val {
        AttrValue::Str(s) => json!({ "stringValue": s }),
        AttrValue::Int(i) => json!({ "intValue": i.to_string() }),
        AttrValue::Float(f) => json!({ "doubleValue": if f.is_finite() { *f } else { 0.0 } }),
        AttrValue::Bool(b) => json!({ "boolValue": b }),
        AttrValue::StrArray(items) => {
            let values: Vec<Value> = items.iter().map(|s| json!({ "stringValue": s })).collect();
            json!({ "arrayValue": { "values": values } })
        }
    };
    json!({ "key": key, "value": v })
}

/// Encode a non-empty slice of completed spans into an OTLP `ExportTraceServiceRequest` JSON body.
pub fn encode_traces(resource_attrs: &[(String, String)], spans: &[SpanRecord]) -> Value {
    let encoded: Vec<Value> = spans
        .iter()
        .map(|s| {
            let attrs: Vec<Value> = s.attributes.iter().map(encode_attr).collect();
            let status = match s.error_code {
                Some(code) => json!({ "code": 2, "message": code }),
                None => json!({ "code": 1 }),
            };
            let mut obj = serde_json::Map::new();
            obj.insert("traceId".into(), json!(s.trace.trace_id_hex()));
            obj.insert("spanId".into(), json!(s.trace.span_id_hex()));
            if let Some(parent) = s.trace.parent_span_id_hex() {
                obj.insert("parentSpanId".into(), json!(parent));
            }
            if let Some(ts) = &s.trace.tracestate {
                obj.insert("traceState".into(), json!(ts));
            }
            obj.insert("name".into(), json!(s.name));
            obj.insert("kind".into(), json!(s.kind));
            obj.insert("startTimeUnixNano".into(), json!(s.start_unix_nano.to_string()));
            obj.insert("endTimeUnixNano".into(), json!(s.end_unix_nano.to_string()));
            obj.insert("attributes".into(), Value::Array(attrs));
            obj.insert("status".into(), status);
            Value::Object(obj)
        })
        .collect();

    json!({
        "resourceSpans": [{
            "resource": encode_resource(resource_attrs),
            "scopeSpans": [{
                "scope": encode_scope(),
                "spans": encoded,
            }],
        }]
    })
}

fn encode_hist_point(
    attrs: Vec<Value>,
    hist: &ExplicitHistogram,
    start_unix_nano: u128,
    now_unix_nano: u128,
) -> Value {
    let bucket_counts: Vec<String> = hist.counts.iter().map(u64::to_string).collect();
    json!({
        "attributes": attrs,
        "startTimeUnixNano": start_unix_nano.to_string(),
        "timeUnixNano": now_unix_nano.to_string(),
        "count": hist.total_count.to_string(),
        "sum": hist.sum,
        "bucketCounts": bucket_counts,
        "explicitBounds": hist.bounds,
    })
}

/// Encode cumulative GenAI histograms and cost sums into `ExportMetricsServiceRequest` JSON.
/// Returns `None` if no metric data points have been recorded yet.
pub fn encode_metrics(
    resource_attrs: &[(String, String)],
    snap: &MetricSnapshot,
    now_unix_nano: u128,
) -> Option<Value> {
    if snap.is_empty() {
        return None;
    }
    let start = snap.start_time_unix_nano;
    let mut metrics = Vec::new();

    if !snap.token_usage.is_empty() {
        let points: Vec<Value> = snap
            .token_usage
            .iter()
            .map(|(k, h)| {
                let attrs = vec![
                    kv_str("gen_ai.operation.name", &k.operation),
                    kv_str("gen_ai.provider.name", &k.provider),
                    kv_str("gen_ai.token.type", &k.token_type),
                    kv_str("gen_ai.request.model", &k.model),
                    kv_str("kurokeep.app_id", &k.app_id),
                    kv_str("kurokeep.resource_id", &k.resource_id),
                ];
                encode_hist_point(attrs, h, start, now_unix_nano)
            })
            .collect();
        metrics.push(json!({
            "name": "gen_ai.client.token.usage",
            "description": "Measures number of input and output tokens used.",
            "unit": "{token}",
            "histogram": {
                "aggregationTemporality": 2,
                "dataPoints": points,
            },
        }));
    }

    if !snap.operation_duration.is_empty() {
        let points: Vec<Value> = snap
            .operation_duration
            .iter()
            .map(|(k, h)| {
                let mut attrs = vec![
                    kv_str("gen_ai.operation.name", &k.operation),
                    kv_str("gen_ai.provider.name", &k.provider),
                    kv_str("gen_ai.request.model", &k.model),
                    kv_str("kurokeep.app_id", &k.app_id),
                    kv_str("kurokeep.resource_id", &k.resource_id),
                ];
                if !k.error_type.is_empty() {
                    attrs.push(kv_str("error.type", &k.error_type));
                }
                encode_hist_point(attrs, h, start, now_unix_nano)
            })
            .collect();
        metrics.push(json!({
            "name": "gen_ai.client.operation.duration",
            "description": "GenAI operation duration.",
            "unit": "s",
            "histogram": {
                "aggregationTemporality": 2,
                "dataPoints": points,
            },
        }));
    }

    if !snap.ttft.is_empty() {
        let points: Vec<Value> = snap
            .ttft
            .iter()
            .map(|(k, h)| {
                let attrs = vec![
                    kv_str("gen_ai.operation.name", &k.operation),
                    kv_str("gen_ai.provider.name", &k.provider),
                    kv_str("gen_ai.request.model", &k.model),
                    kv_str("kurokeep.app_id", &k.app_id),
                    kv_str("kurokeep.resource_id", &k.resource_id),
                ];
                encode_hist_point(attrs, h, start, now_unix_nano)
            })
            .collect();
        metrics.push(json!({
            "name": "gen_ai.server.time_to_first_token",
            "description": "Time to generate first token for streaming GenAI operations.",
            "unit": "s",
            "histogram": {
                "aggregationTemporality": 2,
                "dataPoints": points,
            },
        }));
    }

    if !snap.cost_micros.is_empty() {
        let points: Vec<Value> = snap
            .cost_micros
            .iter()
            .map(|(k, v)| {
                json!({
                    "attributes": [
                        kv_str("gen_ai.operation.name", &k.operation),
                        kv_str("gen_ai.provider.name", &k.provider),
                        kv_str("kurokeep.app_id", &k.app_id),
                        kv_str("kurokeep.resource_id", &k.resource_id),
                    ],
                    "startTimeUnixNano": start.to_string(),
                    "timeUnixNano": now_unix_nano.to_string(),
                    "asInt": v.to_string(),
                })
            })
            .collect();
        metrics.push(json!({
            "name": "kurokeep.cost.micros",
            "description": "Total settled cost in microdollars.",
            "unit": "{microdollar}",
            "sum": {
                "aggregationTemporality": 2,
                "isMonotonic": true,
                "dataPoints": points,
            },
        }));
    }

    Some(json!({
        "resourceMetrics": [{
            "resource": encode_resource(resource_attrs),
            "scopeMetrics": [{
                "scope": encode_scope(),
                "metrics": metrics,
            }],
        }]
    }))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use axum::http::HeaderMap;

    use super::*;
    use crate::telemetry::histograms::{GenAiHistograms, TokenKey};

    #[test]
    fn encodes_traces_without_empty_parent_and_encodes_metrics() {
        let trace = TraceContext::from_headers(&HeaderMap::new(), 1.0, false);
        let child = trace.child();
        let root_span = SpanRecord {
            trace: trace.clone(),
            name: "execute_tool".into(),
            kind: 1,
            start_unix_nano: 1_000,
            end_unix_nano: 2_000,
            attributes: vec![
                ("gen_ai.tool.name".into(), AttrValue::Str("sql_lookup".into())),
                ("gen_ai.usage.input_tokens".into(), AttrValue::Int(42)),
            ],
            error_code: None,
        };
        let child_span = SpanRecord {
            trace: child,
            name: "sql.query".into(),
            kind: 3,
            start_unix_nano: 1_100,
            end_unix_nano: 1_900,
            attributes: Vec::new(),
            error_code: Some("timeout"),
        };

        let res_attrs = vec![("service.name".into(), "kurokeep".into())];
        let payload = encode_traces(&res_attrs, &[root_span, child_span]);
        let spans = payload["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .expect("spans array");
        assert!(spans[0].get("parentSpanId").is_none());
        assert_eq!(spans[0]["status"]["code"], 1);
        assert_eq!(spans[0]["startTimeUnixNano"], "1000");
        assert_eq!(spans[1]["parentSpanId"], trace.span_id_hex());
        assert_eq!(spans[1]["status"]["code"], 2);
        assert_eq!(spans[1]["status"]["message"], "timeout");

        let h = GenAiHistograms::new(500);
        assert!(encode_metrics(&res_attrs, &h.snapshot(), 600).is_none());
        h.record_tokens(
            TokenKey {
                operation: "chat".into(),
                provider: "openai".into(),
                token_type: "input".into(),
                model: "gpt-4o-mini".into(),
                app_id: "demo".into(),
                resource_id: "chat-1".into(),
            },
            12,
        );
        let mp = encode_metrics(&res_attrs, &h.snapshot(), 900).expect("metrics");
        let m = &mp["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
        assert_eq!(m["name"], "gen_ai.client.token.usage");
        assert_eq!(m["histogram"]["dataPoints"][0]["count"], "1");
        assert_eq!(u64::from_str("1").ok(), Some(1));
    }
}

use kernel::trace_context::TraceContext;
use uuid::Uuid;

use super::cap_span_str;
use crate::{
    ledger::SettledRow,
    telemetry::{
        Telemetry,
        histograms::CostKey,
        otlp::{AttrValue, SpanRecord},
    },
};

impl Telemetry {
    #[allow(clippy::too_many_arguments)]
    pub fn record_tool(
        &self,
        trace: &TraceContext,
        app_id: &str,
        resource_id: &str,
        tool_name: &str,
        request_id: Uuid,
        start_unix_nano: u128,
        error_code: Option<&'static str>,
    ) {
        if !self.is_enabled() || !trace.sampled {
            return;
        }
        let tool_capped = cap_span_str(tool_name);
        let mut attrs = vec![
            (
                "gen_ai.operation.name".into(),
                AttrValue::Str("execute_tool".into()),
            ),
            ("gen_ai.tool.name".into(), AttrValue::Str(tool_capped.clone())),
            ("kurokeep.app_id".into(), AttrValue::Str(app_id.into())),
            ("kurokeep.resource_id".into(), AttrValue::Str(resource_id.into())),
            (
                "kurokeep.request_id".into(),
                AttrValue::Str(request_id.to_string()),
            ),
        ];
        if let Some(err) = error_code {
            attrs.push(("error.type".into(), AttrValue::Str(err.into())));
        }
        self.enqueue(SpanRecord {
            trace: trace.clone(),
            name: cap_span_str(&format!("execute_tool {tool_capped}")),
            kind: 1,
            start_unix_nano,
            end_unix_nano: Self::now_unix_nano(),
            attributes: attrs,
            error_code,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_thread_turn(
        &self,
        trace: &TraceContext,
        app_id: &str,
        resource_id: &str,
        thread_id: Uuid,
        request_id: Uuid,
        start_unix_nano: u128,
        error_code: Option<&'static str>,
    ) {
        if !self.is_enabled() || !trace.sampled {
            return;
        }
        let mut attrs = vec![
            (
                "gen_ai.operation.name".into(),
                AttrValue::Str("thread.turn".into()),
            ),
            (
                "gen_ai.conversation.id".into(),
                AttrValue::Str(thread_id.to_string()),
            ),
            ("kurokeep.app_id".into(), AttrValue::Str(app_id.into())),
            ("kurokeep.resource_id".into(), AttrValue::Str(resource_id.into())),
            (
                "kurokeep.request_id".into(),
                AttrValue::Str(request_id.to_string()),
            ),
        ];
        if let Some(err) = error_code {
            attrs.push(("error.type".into(), AttrValue::Str(err.into())));
        }
        self.enqueue(SpanRecord {
            trace: trace.clone(),
            name: "thread.turn".into(),
            kind: 1,
            start_unix_nano,
            end_unix_nano: Self::now_unix_nano(),
            attributes: attrs,
            error_code,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_sql(
        &self,
        trace: &TraceContext,
        app_id: &str,
        resource_id: &str,
        sql_operation: &str,
        request_id: Uuid,
        start_unix_nano: u128,
        row_count: Option<usize>,
        truncated: bool,
        error_code: Option<&'static str>,
    ) {
        if !self.is_enabled() || !trace.sampled {
            return;
        }
        let op_capped = cap_span_str(sql_operation);
        let mut attrs = vec![
            ("gen_ai.operation.name".into(), AttrValue::Str("sql.query".into())),
            ("kurokeep.app_id".into(), AttrValue::Str(app_id.into())),
            ("kurokeep.resource_id".into(), AttrValue::Str(resource_id.into())),
            ("kurokeep.sql_operation".into(), AttrValue::Str(op_capped.clone())),
            ("kurokeep.truncated".into(), AttrValue::Bool(truncated)),
            (
                "kurokeep.request_id".into(),
                AttrValue::Str(request_id.to_string()),
            ),
        ];
        if let Some(n) = row_count {
            attrs.push((
                "kurokeep.row_count".into(),
                AttrValue::Int(i64::try_from(n).unwrap_or(i64::MAX)),
            ));
        }
        if let Some(err) = error_code {
            attrs.push(("error.type".into(), AttrValue::Str(err.into())));
        }
        self.enqueue(SpanRecord {
            trace: trace.clone(),
            name: cap_span_str(&format!("sql.query {op_capped}")),
            kind: 3,
            start_unix_nano,
            end_unix_nano: Self::now_unix_nano(),
            attributes: attrs,
            error_code,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_search(
        &self,
        trace: &TraceContext,
        operation: &'static str,
        provider: &str,
        app_id: &str,
        resource_id: &str,
        corpus: &str,
        request_id: Uuid,
        start_unix_nano: u128,
        hit_count: Option<usize>,
        cost_micros: Option<i64>,
        error_code: Option<&'static str>,
    ) {
        let Some(inner) = self.enabled() else {
            return;
        };
        if let Some(cost) = cost_micros {
            inner.histograms.record_cost_micros(
                CostKey {
                    operation: operation.into(),
                    provider: provider.into(),
                    app_id: app_id.into(),
                    resource_id: resource_id.into(),
                },
                cost,
            );
        }
        if !trace.sampled {
            return;
        }
        let corpus_capped = cap_span_str(corpus);
        let mut attrs = vec![
            ("gen_ai.operation.name".into(), AttrValue::Str(operation.into())),
            ("gen_ai.provider.name".into(), AttrValue::Str(provider.into())),
            ("kurokeep.app_id".into(), AttrValue::Str(app_id.into())),
            ("kurokeep.resource_id".into(), AttrValue::Str(resource_id.into())),
            ("kurokeep.corpus".into(), AttrValue::Str(corpus_capped.clone())),
            (
                "kurokeep.request_id".into(),
                AttrValue::Str(request_id.to_string()),
            ),
        ];
        if let Some(n) = hit_count {
            attrs.push((
                "kurokeep.hit_count".into(),
                AttrValue::Int(i64::try_from(n).unwrap_or(i64::MAX)),
            ));
        }
        if let Some(cost) = cost_micros {
            attrs.push(("kurokeep.cost_micros".into(), AttrValue::Int(cost)));
        }
        if let Some(err) = error_code {
            attrs.push(("error.type".into(), AttrValue::Str(err.into())));
        }
        self.enqueue(SpanRecord {
            trace: trace.clone(),
            name: cap_span_str(&format!("{operation} {corpus_capped}")),
            kind: 3,
            start_unix_nano,
            end_unix_nano: Self::now_unix_nano(),
            attributes: attrs,
            error_code,
        });
    }
}

/// Context captured before managed search dispatches so the spawned owner can record final
/// OTel cost and outcome regardless of client disconnect.
pub struct SearchSpanCtx {
    pub trace: TraceContext,
    pub operation: &'static str,
    pub provider: &'static str,
    pub app_id: String,
    pub resource_id: String,
    pub corpus: String,
    pub request_id: Uuid,
    pub start_ns: u128,
}

impl SearchSpanCtx {
    pub fn new(
        ask: &crate::requests::Ask<'_>,
        trace: &TraceContext,
        provider: &'static str,
        corpus: &str,
        start_ns: u128,
    ) -> Self {
        Self {
            trace: trace.clone(),
            operation: ask.op.as_str(),
            provider,
            app_id: ask.app.to_owned(),
            resource_id: ask.resource.to_owned(),
            corpus: corpus.to_owned(),
            request_id: ask.ctx.id,
            start_ns,
        }
    }

    pub fn record_managed(
        &self,
        telemetry: &Telemetry,
        hits: Option<usize>,
        settled: Option<&SettledRow>,
        err: Option<&'static str>,
    ) {
        telemetry.record_search(
            &self.trace,
            self.operation,
            self.provider,
            &self.app_id,
            &self.resource_id,
            &self.corpus,
            self.request_id,
            self.start_ns,
            hits,
            settled.map(|s| s.cost_micros),
            err,
        );
    }
}

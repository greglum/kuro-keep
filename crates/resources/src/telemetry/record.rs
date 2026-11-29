//! Span and GenAI metric recording methods on `Telemetry`, keeping callers compact.

use kernel::trace_context::TraceContext;
use uuid::Uuid;

use super::{
    Telemetry,
    histograms::{CostKey, DurationKey, TokenKey, TtftKey},
    otlp::{AttrValue, SpanRecord},
};
use crate::ledger::{SettledRow, Terminal, Transition};

const MAX_SPAN_STR_BYTES: usize = 256;

pub(super) fn cap_span_str(s: &str) -> String {
    if s.len() <= MAX_SPAN_STR_BYTES {
        return s.to_owned();
    }
    let mut end = MAX_SPAN_STR_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Billing outcome passed into GenAI telemetry so OTLP settled state and cost reflect committed
/// PostgreSQL transitions rather than proposed terminals.
pub enum BillingCommit<'a> {
    ReleasedNoCharge,
    FromLedger {
        proposed: &'a Terminal,
        transition: Option<&'a Transition>,
        provider_usage: Option<(i64, i64)>,
    },
}

fn billing_fields(c: &BillingCommit<'_>) -> (&'static str, Option<i64>, Option<i64>, Option<i64>) {
    match c {
        BillingCommit::ReleasedNoCharge => ("released_no_charge", None, None, None),
        BillingCommit::FromLedger {
            proposed,
            transition,
            provider_usage,
        } => {
            if let Some(tr) = transition
                && let Some(settled) = &tr.settled
            {
                let cost = matches!(proposed, Terminal::Settled { cost: Some(_), .. })
                    .then_some(settled.cost_micros);
                return (
                    "settled",
                    Some(settled.input_tokens),
                    Some(settled.output_tokens),
                    cost,
                );
            }
            let state = match transition {
                Some(tr) if tr.changed => match proposed {
                    Terminal::Settled { .. } => "uncommitted",
                    _ => proposed.state(),
                },
                _ => "uncommitted",
            };
            let valid_usage = provider_usage.filter(|(i, o)| *i >= 0 && *o >= 0);
            let (inp, out) = match (valid_usage, proposed) {
                (Some((i, o)), _) => (Some(i), Some(o)),
                (None, Terminal::Settled { input, output, .. }) => (Some(*input), Some(*output)),
                (None, _) => (None, None),
            };
            (state, inp, out, None)
        }
    }
}

/// Per-dispatch timing and metadata captured before `req` is moved into the stream driver.
pub struct ChatTimer {
    pub model: String,
    pub max_tokens: u32,
    pub start_ns: u128,
    pub started: std::time::Instant,
}

impl ChatTimer {
    pub fn start(req: &crate::model::GenerateRequest) -> Self {
        Self {
            model: req.model.clone(),
            max_tokens: req.max_tokens,
            start_ns: Telemetry::now_unix_nano(),
            started: std::time::Instant::now(),
        }
    }
}

/// Observation recorded at the end of a model invocation (`chat`, `embeddings`, `decide`).
pub struct ModelObservation<'a> {
    pub trace: &'a TraceContext,
    pub operation: &'static str,
    pub provider: &'static str,
    pub model: &'a str,
    pub app_id: &'a str,
    pub resource_id: &'a str,
    pub request_id: Uuid,
    pub start_unix_nano: u128,
    pub duration_secs: f64,
    pub ttft_secs: Option<f64>,
    pub max_tokens: Option<u32>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cost_micros: Option<i64>,
    pub finish_reason: Option<&'a str>,
    pub billing_state: &'a str,
    pub error_code: Option<&'static str>,
}

impl Telemetry {
    /// Record an early `released_no_charge` chat failure before streaming starts.
    pub fn record_chat_drop(
        &self,
        ticket: &crate::paid::Ticket,
        timer: &ChatTimer,
        error_code: &'static str,
    ) {
        self.record_ticket_outcome(
            ticket,
            &ticket.trace,
            "chat",
            &timer.model,
            Some(timer.max_tokens),
            timer.start_ns,
            timer.started.elapsed().as_secs_f64(),
            None,
            BillingCommit::ReleasedNoCharge,
            None,
            Some(error_code),
        );
    }

    /// Record a completed `chat` invocation with optional TTFT and committed ledger settlement.
    #[allow(clippy::too_many_arguments)]
    pub fn record_chat(
        &self,
        ticket: &crate::paid::Ticket,
        timer: &ChatTimer,
        ttft_secs: Option<f64>,
        commit: BillingCommit<'_>,
        finish_reason: Option<&str>,
        outcome: &'static str,
    ) {
        self.record_ticket_outcome(
            ticket,
            &ticket.trace,
            "chat",
            &timer.model,
            Some(timer.max_tokens),
            timer.start_ns,
            timer.started.elapsed().as_secs_f64(),
            ttft_secs,
            commit,
            finish_reason,
            (outcome != "ok").then_some(outcome),
        );
    }

    /// Extract `ModelObservation` from a [`crate::paid::Ticket`] and [`BillingCommit`], then record it.
    #[allow(clippy::too_many_arguments)]
    pub fn record_ticket_outcome(
        &self,
        ticket: &crate::paid::Ticket,
        trace: &TraceContext,
        operation: &'static str,
        model: &str,
        max_tokens: Option<u32>,
        start_unix_nano: u128,
        duration_secs: f64,
        ttft_secs: Option<f64>,
        commit: BillingCommit<'_>,
        finish_reason: Option<&str>,
        error_code: Option<&'static str>,
    ) {
        let (billing_state, input_tokens, output_tokens, cost_micros) = billing_fields(&commit);
        self.record_model(ModelObservation {
            trace,
            operation,
            provider: ticket.provider.otel_name(),
            model,
            app_id: &ticket.app_id,
            resource_id: &ticket.resource_id,
            request_id: ticket.request_id,
            start_unix_nano,
            duration_secs,
            ttft_secs,
            max_tokens,
            input_tokens,
            output_tokens,
            cost_micros,
            finish_reason,
            billing_state,
            error_code,
        });
    }

    /// Record GenAI client histograms/cost counters and emit a `CLIENT` span when sampled.
    pub fn record_model(&self, rec: ModelObservation<'_>) {
        let Some(inner) = self.enabled() else {
            return;
        };
        inner.histograms.record_duration(
            DurationKey {
                operation: rec.operation.into(),
                provider: rec.provider.into(),
                model: rec.model.into(),
                app_id: rec.app_id.into(),
                resource_id: rec.resource_id.into(),
                error_type: rec.error_code.unwrap_or("").into(),
            },
            rec.duration_secs,
        );
        if let Some(ttft) = rec.ttft_secs {
            inner.histograms.record_ttft(
                TtftKey {
                    operation: rec.operation.into(),
                    provider: rec.provider.into(),
                    model: rec.model.into(),
                    app_id: rec.app_id.into(),
                    resource_id: rec.resource_id.into(),
                },
                ttft,
            );
        }
        if let Some(inp) = rec.input_tokens {
            inner.histograms.record_tokens(
                TokenKey {
                    operation: rec.operation.into(),
                    provider: rec.provider.into(),
                    token_type: "input".into(),
                    model: rec.model.into(),
                    app_id: rec.app_id.into(),
                    resource_id: rec.resource_id.into(),
                },
                inp,
            );
        }
        if let Some(out) = rec.output_tokens {
            inner.histograms.record_tokens(
                TokenKey {
                    operation: rec.operation.into(),
                    provider: rec.provider.into(),
                    token_type: "output".into(),
                    model: rec.model.into(),
                    app_id: rec.app_id.into(),
                    resource_id: rec.resource_id.into(),
                },
                out,
            );
        }
        if let Some(cost) = rec.cost_micros {
            inner.histograms.record_cost_micros(
                CostKey {
                    operation: rec.operation.into(),
                    provider: rec.provider.into(),
                    app_id: rec.app_id.into(),
                    resource_id: rec.resource_id.into(),
                },
                cost,
            );
        }

        if !rec.trace.sampled {
            return;
        }
        let model_capped = cap_span_str(rec.model);
        let mut attrs = vec![
            (
                "gen_ai.operation.name".into(),
                AttrValue::Str(rec.operation.into()),
            ),
            ("gen_ai.provider.name".into(), AttrValue::Str(rec.provider.into())),
            (
                "gen_ai.request.model".into(),
                AttrValue::Str(model_capped.clone()),
            ),
            ("kurokeep.app_id".into(), AttrValue::Str(rec.app_id.into())),
            (
                "kurokeep.resource_id".into(),
                AttrValue::Str(rec.resource_id.into()),
            ),
            (
                "kurokeep.request_id".into(),
                AttrValue::Str(rec.request_id.to_string()),
            ),
            (
                "kurokeep.billing_state".into(),
                AttrValue::Str(rec.billing_state.into()),
            ),
        ];
        if let Some(m) = rec.max_tokens {
            attrs.push(("gen_ai.request.max_tokens".into(), AttrValue::Int(i64::from(m))));
        }
        if let Some(inp) = rec.input_tokens {
            attrs.push(("gen_ai.usage.input_tokens".into(), AttrValue::Int(inp)));
        }
        if let Some(out) = rec.output_tokens {
            attrs.push(("gen_ai.usage.output_tokens".into(), AttrValue::Int(out)));
        }
        if let Some(cost) = rec.cost_micros {
            attrs.push(("kurokeep.cost_micros".into(), AttrValue::Int(cost)));
        }
        if let Some(reason) = rec.finish_reason {
            attrs.push((
                "gen_ai.response.finish_reasons".into(),
                AttrValue::StrArray(vec![reason.to_owned()]),
            ));
        }
        if let Some(err) = rec.error_code {
            attrs.push(("error.type".into(), AttrValue::Str(err.into())));
        }
        self.enqueue(SpanRecord {
            trace: rec.trace.clone(),
            name: cap_span_str(&format!("{} {}", rec.operation, model_capped)),
            kind: 3,
            start_unix_nano: rec.start_unix_nano,
            end_unix_nano: Self::now_unix_nano(),
            attributes: attrs,
            error_code: rec.error_code,
        });
    }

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

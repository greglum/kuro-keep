//! Span and GenAI metric recording methods on `Telemetry`, keeping callers compact.

mod operations;

use kernel::trace_context::TraceContext;
use uuid::Uuid;

use super::{
    Telemetry,
    histograms::{CostKey, DurationKey, TokenKey, TtftKey},
    otlp::{AttrValue, SpanRecord},
};
use crate::ledger::{Terminal, Transition};

pub use operations::SearchSpanCtx;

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
    ReleasedNoCharge {
        confirmed: bool,
    },
    FromLedger {
        proposed: &'a Terminal,
        transition: Option<&'a Transition>,
        confirmed: bool,
        provider_usage: Option<(i64, i64)>,
    },
}

fn billing_fields(c: &BillingCommit<'_>) -> (&'static str, Option<i64>, Option<i64>, Option<i64>) {
    match c {
        BillingCommit::ReleasedNoCharge { confirmed } => (
            if *confirmed {
                "released_no_charge"
            } else {
                "uncommitted"
            },
            None,
            None,
            None,
        ),
        BillingCommit::FromLedger {
            proposed,
            transition,
            confirmed,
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
            let state = if *confirmed {
                proposed.state()
            } else {
                "uncommitted"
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
    /// Record an early chat failure and whether the hold was released.
    pub fn record_chat_drop(
        &self,
        ticket: &crate::paid::Ticket,
        timer: &ChatTimer,
        error_code: &'static str,
        released_confirmed: bool,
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
            BillingCommit::ReleasedNoCharge {
                confirmed: released_confirmed,
            },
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

    /// Extract `ModelObservation` from a `crate::paid::Ticket` and [`BillingCommit`], then record it.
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_telemetry_requires_confirmation() {
        for (confirmed, state) in [(true, "released_no_charge"), (false, "uncommitted")] {
            assert_eq!(
                billing_fields(&BillingCommit::ReleasedNoCharge { confirmed }),
                (state, None, None, None)
            );
        }
    }

    #[test]
    fn settlement_retry_reports_confirmed_state_without_recording_cost_again() {
        let proposed = Terminal::Settled {
            input: 7,
            output: 3,
            cost: Some(20),
        };
        let unchanged = Transition {
            changed: false,
            settled: None,
        };
        for (confirmed, state) in [(true, "settled"), (false, "uncommitted")] {
            assert_eq!(
                billing_fields(&BillingCommit::FromLedger {
                    proposed: &proposed,
                    transition: Some(&unchanged),
                    confirmed,
                    provider_usage: Some((7, 3)),
                }),
                (state, Some(7), Some(3), None)
            );
        }
    }
}

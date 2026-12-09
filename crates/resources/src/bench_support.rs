//! Access to internal hot paths for the Cargo benchmark.

use futures::FutureExt;
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

pub use crate::{
    accounting::chat_input_tokens,
    config::SqlConfig,
    guardrails::engine::{
        EvalStage, GuardrailAction, GuardrailRule, GuardrailStage, PiiKind, PolicySpec, evaluate_text,
    },
    model::{Message, ToolCall, ToolChoice, ToolDefinition},
    sql::statement::check as check_sql,
};

use crate::{
    guardrails::{prepared::GuardCaller, runtime::evaluate_output_parts_with_policies},
    process_metrics::ProcessMetrics,
};

pub struct CleanToolJson {
    pool: PgPool,
    metrics: ProcessMetrics,
}

impl CleanToolJson {
    pub fn new() -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .min_connections(0)
            .connect_lazy("postgres://localhost/bench")?;
        Ok(Self {
            pool,
            metrics: ProcessMetrics::new(),
        })
    }

    pub fn evaluate(&self, policies: &[PolicySpec], calls: &[ToolCall]) -> Vec<ToolCall> {
        // Clean arguments skip hit recording. Poll once so the benchmark never waits on I/O.
        evaluate_output_parts_with_policies(
            &self.pool,
            &self.metrics,
            GuardCaller {
                request_id: Uuid::nil(),
                app_id: "bench",
                principal_id: Uuid::nil(),
                api_key_id: None,
            },
            policies,
            "",
            calls,
            None,
        )
        .now_or_never()
        .expect("clean tool calls must not wait on the database")
        .expect("clean tool calls must evaluate")
        .expect("clean tool calls must pass")
        .1
    }
}

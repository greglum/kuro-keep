use axum::{
    Json,
    extract::State as AxState,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use kernel::{ApiError, ApiResult, Code, PathArgs, context::Operator};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json as DbJson};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::state::State;

#[derive(Deserialize, Serialize, ToSchema)]
pub struct RequestDetailResponse {
    #[schema(value_type = String, format = "uuid")]
    root_request_id: Uuid,
    route_id: Option<String>,
    /// Whether retained routing metadata identifies the root and its linked attempts.
    attempt_history_available: bool,
    attempts: Vec<RequestAttemptDetail>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct RequestAttemptDetail {
    #[schema(value_type = String, format = "uuid")]
    id: Uuid,
    #[schema(value_type = Option<String>, format = "uuid")]
    parent_request_id: Option<Uuid>,
    app_id: String,
    resource_id: String,
    resource_revision: Option<i32>,
    route_id: Option<String>,
    operation: String,
    outcome: String,
    key_prefix: Option<String>,
    started_at: String,
    finished_at: Option<String>,
    duration_ms: Option<i64>,
    ledger: Option<LedgerDetail>,
    /// Up to 50 hits for this attempt, earliest first.
    guardrail_hits: Vec<GuardrailHitDetail>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct LedgerDetail {
    state: String,
    est_tokens: i64,
    est_cost_micros: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cost_micros: Option<i64>,
    unresolved_reason: Option<String>,
    period: String,
    reserved_at: String,
    dispatched_at: Option<String>,
    finished_at: Option<String>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct GuardrailHitDetail {
    policy_id: String,
    stage: String,
    action: String,
    created_at: String,
}

#[utoipa::path(
    get, path = "/api/v1/admin/requests/{id}", tag = "ledger",
    params(("id" = String, Path, description = "Request or retry UUID")),
    responses(
        (status = 200, description = "Retained request diagnostics", body = RequestDetailResponse),
        (status = 400, description = "Invalid request UUID", body = kernel::openapi::ErrorBody),
        (status = 404, description = "Request not found", body = kernel::openapi::ErrorBody),
        (status = "4XX", description = "Refused", body = kernel::openapi::ErrorBody),
        (status = "5XX", description = "Unavailable", body = kernel::openapi::ErrorBody),
    )
)]
pub async fn get(
    AxState(state): AxState<State>,
    _op: Operator,
    path: Result<PathArgs<String>, ApiError>,
) -> Response {
    let Some(id) = path.ok().and_then(|PathArgs(raw)| raw.parse::<Uuid>().ok()) else {
        return (
            StatusCode::BAD_REQUEST,
            ApiError::validation("The request ID must be a UUID."),
        )
            .into_response();
    };
    load(&state.kernel.db, id).await.into_response()
}

async fn load(db: &PgPool, id: Uuid) -> ApiResult<Json<RequestDetailResponse>> {
    let DbJson(detail) = sqlx::query_scalar(
        "WITH requested AS (
             SELECT COALESCE(parent_request_id, id) AS root_id, route_id
               FROM resource_requests WHERE id = $1
         ),
         attempts AS (
             SELECT q.id, q.parent_request_id, q.app_id, q.resource_id, q.resource_revision,
                    q.route_id, q.operation, q.outcome, k.key_prefix,
                    q.started_at, q.finished_at, q.duration_ms,
                    CASE WHEN p.request_id IS NOT NULL THEN jsonb_build_object(
                        'state', p.state, 'est_tokens', p.est_tokens,
                        'est_cost_micros', p.est_cost_micros, 'input_tokens', p.input_tokens,
                        'output_tokens', p.output_tokens, 'cost_micros', p.cost_micros,
                        'unresolved_reason', p.unresolved_reason, 'period', p.period,
                        'reserved_at', p.reserved_at, 'dispatched_at', p.dispatched_at,
                        'finished_at', p.finished_at
                    ) END AS ledger,
                    COALESCE(h.items, '[]'::jsonb) AS guardrail_hits
               FROM requested r
               JOIN resource_requests q ON q.id = r.root_id OR q.parent_request_id = r.root_id
               LEFT JOIN paid_operations p ON p.request_id = q.id
               LEFT JOIN api_keys k ON k.id = q.api_key_id
               CROSS JOIN LATERAL (
                   SELECT jsonb_agg(
                       jsonb_build_object('policy_id', hits.policy_id, 'stage', hits.stage,
                                          'action', hits.action, 'created_at', hits.created_at)
                       ORDER BY hits.created_at, hits.id
                   ) AS items
                   FROM (
                       SELECT id, policy_id, stage, action, created_at
                         FROM guardrail_hits WHERE request_id = q.id
                        ORDER BY created_at, id LIMIT 50
                   ) hits
               ) h
         )
         SELECT jsonb_build_object(
             'root_request_id', r.root_id, 'route_id', r.route_id,
             'attempt_history_available', r.route_id IS NOT NULL
                 AND EXISTS (SELECT 1 FROM attempts WHERE id = r.root_id),
             'attempts', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.started_at, a.id) FROM attempts a)
         ) FROM requested r",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| ApiError::new(Code::NotFound))?;
    Ok(Json(detail))
}

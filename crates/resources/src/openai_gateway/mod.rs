//! OpenAI-compatible gateway routes (`/v1/models`, `/v1/chat/completions`, `/v1/embeddings`).
//! Authenticates via `kernel::api_key::ApiKeyAuth`, enforces three-way grants, reserves
//! microdollars idempotently (with optional per-key ceilings), and reuses `generate` and
//! `embed` owner tasks so usage settles even if a client disconnects mid-stream.

mod chat;
mod stream;

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
pub use chat::chat_completions;
use kernel::{
    ApiError, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, id::is_valid_id, sha256_hex,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    accounting::text_tokens,
    capabilities, embed,
    model::EmbedPurpose,
    paid::{self, Spec},
    requests::{self, Ask},
    state::State,
};

pub(crate) fn openai_error(err: ApiError) -> Response {
    let (status, err_type) = match err.code {
        Code::Unauthenticated => (StatusCode::UNAUTHORIZED, "authentication_error"),
        Code::Forbidden | Code::AppContextMismatch | Code::CsrfFailed => {
            (StatusCode::FORBIDDEN, "permission_error")
        }
        Code::NotFound | Code::UnknownOrigin => (StatusCode::NOT_FOUND, "invalid_request_error"),
        Code::ValidationFailed
        | Code::UnsupportedCapability
        | Code::UnsupportedOption
        | Code::KeyExpired
        | Code::DecisionInvalid => (StatusCode::BAD_REQUEST, "invalid_request_error"),
        Code::Conflict | Code::IdempotencyConflict => (StatusCode::CONFLICT, "invalid_request_error"),
        Code::AllowanceExhausted if err.retry_after_secs.is_some() => {
            (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error")
        }
        Code::AllowanceExhausted => (StatusCode::TOO_MANY_REQUESTS, "insufficient_quota"),
        Code::Overloaded => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
        Code::UpstreamFailed => (StatusCode::BAD_GATEWAY, "upstream_error"),
        Code::Unavailable | Code::StoragePressure | Code::EgressBudgetExhausted => {
            (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable")
        }
        Code::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "server_error"),
    };
    let fallback = match err.code {
        Code::Forbidden => "This API key does not have access to the requested resource.",
        Code::AllowanceExhausted => "Quota or budget limit reached.",
        Code::Overloaded => "The gateway is busy. Retry shortly.",
        Code::UpstreamFailed => "An upstream model provider failed.",
        _ => "Request failed.",
    };
    let code_str = match (&err.code, err.field.as_deref()) {
        (Code::ValidationFailed, Some("guardrail")) => "content_filter",
        (Code::Forbidden, Some("guardrail_lock")) => "guardrail_locked",
        (Code::AllowanceExhausted, _) if err.retry_after_secs.is_some() => "rate_limit_exceeded",
        _ => err.code.as_str(),
    };
    let msg = err.message.unwrap_or_else(|| fallback.to_owned());
    let mut resp = (
        status,
        Json(json!({
            "error": {
                "message": msg,
                "type": err_type,
                "param": err.field,
                "code": code_str,
            }
        })),
    )
        .into_response();
    if let Some(secs) = err.retry_after_secs
        && let Ok(v) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// `GET /v1/models`: list enabled model resources accessible by this API key.
pub async fn models(AxState(state): AxState<State>, _ctx: RequestCtx, key: ApiKeyAuth) -> Response {
    let ops: Vec<String> = [Operation::ModelGenerate, Operation::ModelEmbed]
        .into_iter()
        .filter(|op| key.allows(*op))
        .map(|op| op.as_str().to_owned())
        .collect();
    if ops.is_empty() {
        return Json(json!({ "object": "list", "data": [] })).into_response();
    }
    let rows: Result<Vec<(String, Vec<String>, i64)>, sqlx::Error> = sqlx::query_as(
        "SELECT DISTINCT r.id, rv.capabilities, extract(epoch FROM r.created_at)::bigint AS created
           FROM resources r
           JOIN resource_revisions rv ON rv.resource_id = r.id AND rv.revision = r.current_revision
           JOIN apps a ON a.id = $2 AND a.enabled
           JOIN app_resource_grants ag ON ag.app_id = a.id AND ag.resource_id = r.id
          WHERE r.enabled AND r.kind = 'model' AND ag.operation = ANY($3)
            AND (EXISTS (SELECT 1 FROM user_app_access ua WHERE ua.app_id = a.id AND ua.principal_id = $1)
                 OR EXISTS (SELECT 1 FROM group_members gm
                              JOIN group_app_access ga ON ga.group_id = gm.group_id
                             WHERE gm.principal_id = $1 AND ga.app_id = a.id))
            AND (EXISTS (SELECT 1 FROM user_resource_grants ug
                          WHERE ug.principal_id = $1 AND ug.resource_id = r.id AND ug.operation = ag.operation)
                 OR EXISTS (SELECT 1 FROM group_members gm
                              JOIN group_resource_grants gg ON gg.group_id = gm.group_id
                             WHERE gm.principal_id = $1 AND gg.resource_id = r.id AND gg.operation = ag.operation))
          ORDER BY r.id",
    )
    .bind(key.principal.id)
    .bind(&key.app_id)
    .bind(&ops)
    .fetch_all(&state.kernel.db)
    .await;

    match rows {
        Ok(items) => {
            let mut seen: std::collections::HashSet<String> =
                items.iter().map(|(id, _, _)| id.clone()).collect();
            let gen_ids: Vec<String> = items
                .iter()
                .filter(|(_, caps, _)| caps.iter().any(|c| c == Operation::ModelGenerate.as_str()))
                .map(|(id, _, _)| id.clone())
                .collect();
            let mut data: Vec<_> = items
                .into_iter()
                .map(|(id, capabilities, created)| {
                    json!({
                        "id": id,
                        "object": "model",
                        "created": created,
                        "owned_by": "kurogate",
                        "capabilities": capabilities,
                    })
                })
                .collect();
            if key.allows(Operation::ModelGenerate) && !gen_ids.is_empty() {
                match crate::routing::runtime::list_authorized_routes(&state.kernel.db, &key.app_id, &gen_ids)
                    .await
                {
                    Ok(routes) => {
                        for r in routes {
                            if seen.insert(r.id.clone()) {
                                data.push(json!({
                                    "id": r.id,
                                    "object": "model",
                                    "created": r.created,
                                    "owned_by": "kurogate-route",
                                    "route_strategy": r.strategy,
                                    "capabilities": ["model.generate"],
                                }));
                            }
                        }
                    }
                    Err(e) => return openai_error(e),
                }
            }
            Json(json!({ "object": "list", "data": data })).into_response()
        }
        Err(e) => openai_error(ApiError::from(e)),
    }
}

#[derive(Deserialize)]
struct EmbedBody {
    model: String,
    input: EmbedInput,
    #[serde(default)]
    dimensions: Option<u32>,
    #[serde(default)]
    encoding_format: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum EmbedInput {
    Single(String),
    Many(Vec<String>),
}

/// `POST /v1/embeddings`: OpenAI-compatible embeddings endpoint.
pub async fn embeddings(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !key.allows(Operation::ModelEmbed) {
        return openai_error(ApiError::with_message(
            Code::Forbidden,
            "This API key lacks the model.embed scope.",
        ));
    }
    let parsed: EmbedBody = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(_) => return openai_error(ApiError::validation("Invalid JSON body for embeddings.")),
    };
    if !is_valid_id(&parsed.model) {
        return openai_error(ApiError::validation("Invalid model resource id.").field("model"));
    }
    if parsed
        .encoding_format
        .as_deref()
        .is_some_and(|fmt| fmt != "float")
    {
        return openai_error(
            ApiError::validation("Only float encoding_format is supported.").field("encoding_format"),
        );
    }
    let inputs = match parsed.input {
        EmbedInput::Single(s) => vec![s],
        EmbedInput::Many(v) => v,
    };
    let limits = &state.kernel.config.limits;
    let chars: usize = inputs.iter().map(|s| s.chars().count()).sum();
    if inputs.is_empty()
        || inputs.len() > kernel::config::MODEL_MAX_ITEMS
        || chars > limits.model_max_input_chars
    {
        return openai_error(
            ApiError::validation(format!(
                "Send 1 to {} inputs within {} characters total.",
                kernel::config::MODEL_MAX_ITEMS,
                limits.model_max_input_chars
            ))
            .field("input"),
        );
    }
    let ask = Ask {
        ctx: &ctx,
        app: &key.app_id,
        principal: key.principal.id,
        resource: &parsed.model,
        op: Operation::ModelEmbed,
        api_key_id: Some(key.id),
        key_monthly_budget_micros: key.monthly_budget_micros,
        key_tpm_limit: key.tpm_limit,
    };
    let input_bytes = match serde_json::to_vec(&(&parsed.model, &inputs)) {
        Ok(b) => b,
        Err(e) => {
            return openai_error(requests::refused(&state.kernel.db, &ask, ApiError::internal(e)).await);
        }
    };
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelEmbed,
        input_hash: sha256_hex(input_bytes),
        input_tokens: text_tokens(inputs.iter().map(String::as_str)),
        max_tokens: 0,
        idempotency_scope: None,
        failover_from: None,
    };
    let dims = parsed.dimensions;
    let (paid, _) = match paid::admit_with_optional_key(&state, &ask, &headers, spec, |m, _| {
        capabilities::check_embed(m, dims)
    })
    .await
    {
        Ok(v) => v,
        Err(e) => return openai_error(requests::refused(&state.kernel.db, &ask, e).await),
    };
    let ticket = match paid.ticket(&state.kernel.db, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return *duplicate,
    };
    match embed::run(&state, ticket, inputs, EmbedPurpose::Document, true).await {
        Ok(out) => {
            let data: Vec<_> = out
                .result
                .vectors
                .into_iter()
                .enumerate()
                .map(|(index, embedding)| {
                    json!({
                        "object": "embedding",
                        "embedding": embedding,
                        "index": index,
                    })
                })
                .collect();
            let tokens = out.result.input_tokens;
            Json(json!({
                "object": "list",
                "data": data,
                "model": parsed.model,
                "usage": {
                    "prompt_tokens": tokens,
                    "total_tokens": tokens,
                }
            }))
            .into_response()
        }
        Err(e) => openai_error(e),
    }
}

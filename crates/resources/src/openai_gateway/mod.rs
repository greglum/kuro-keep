//! OpenAI-compatible gateway routes (`/v1/models`, `/v1/chat/completions`, `/v1/embeddings`).
//! Authenticates via `kernel::api_key::ApiKeyAuth`, enforces three-way grants, reserves
//! microdollars idempotently (with optional per-key ceilings), and reuses `generate` and
//! `embed` owner tasks so usage settles even if a client disconnects mid-stream.

mod chat;
pub(crate) mod parse;
pub(crate) mod stream;
pub(crate) mod tools;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State as AxState, rejection::PathRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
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
    let param = err.field.as_deref().map(|f| f.trim_start_matches('/'));
    let msg = err.message.unwrap_or_else(|| fallback.to_owned());
    let mut resp = (
        status,
        Json(json!({
            "error": {
                "message": msg,
                "type": err_type,
                "param": param,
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

async fn discover_models(state: &State, key: &ApiKeyAuth) -> Result<Vec<serde_json::Value>, ApiError> {
    let ops: Vec<&'static str> = [Operation::ModelGenerate, Operation::ModelEmbed]
        .into_iter()
        .filter(|op| key.allows(*op))
        .map(Operation::as_str)
        .collect();
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = state.kernel.db.acquire().await?;
    let rows = crate::app_api::granted_resources(&mut conn, &key.app_id, key.principal.id).await?;
    drop(conn);

    let items: Vec<_> = rows
        .into_iter()
        .filter(|r| {
            r.kind == "model"
                && ops
                    .iter()
                    .any(|op| r.operations.iter().any(|g| g == op) && r.capabilities.iter().any(|c| c == op))
        })
        .collect();

    let mut seen: std::collections::HashSet<String> = items.iter().map(|r| r.id.clone()).collect();
    let gen_ids: Vec<String> = items
        .iter()
        .filter(|r| {
            r.operations
                .iter()
                .any(|o| o == Operation::ModelGenerate.as_str())
                && r.capabilities
                    .iter()
                    .any(|c| c == Operation::ModelGenerate.as_str())
        })
        .map(|r| r.id.clone())
        .collect();
    let mut data: Vec<_> = items
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id,
                "object": "model",
                "created": r.created,
                "owned_by": "kurokeep",
                "capabilities": r.capabilities,
            })
        })
        .collect();
    if key.allows(Operation::ModelGenerate) && !gen_ids.is_empty() {
        let routes =
            crate::routing::runtime::list_authorized_routes(&state.kernel.db, &key.app_id, &gen_ids).await?;
        for r in routes {
            if seen.insert(r.id.clone()) {
                data.push(json!({
                    "id": r.id,
                    "object": "model",
                    "created": r.created,
                    "owned_by": "kurokeep-route",
                    "route_strategy": r.strategy,
                    "capabilities": ["model.generate"],
                }));
            }
        }
    }
    Ok(data)
}

/// `GET /v1/models`: list enabled model resources and route aliases accessible by this API key.
pub async fn models(AxState(state): AxState<State>, _ctx: RequestCtx, key: ApiKeyAuth) -> Response {
    match discover_models(&state, &key).await {
        Ok(data) => Json(json!({ "object": "list", "data": data })).into_response(),
        Err(e) => openai_error(e),
    }
}

/// `GET /v1/models/{model}`: retrieve one authorized model resource or route alias by ID.
/// Unknown, invalid, disabled, or ungranted IDs all answer 404 to avoid leaking model existence.
pub async fn get_model(
    AxState(state): AxState<State>,
    _ctx: RequestCtx,
    key: ApiKeyAuth,
    model: Result<Path<String>, PathRejection>,
) -> Response {
    let Ok(Path(model)) = model else {
        return openai_error(ApiError::with_message(Code::NotFound, "Model not found."));
    };
    if !is_valid_id(&model) {
        return openai_error(ApiError::with_message(Code::NotFound, "Model not found."));
    }
    match discover_models(&state, &key).await {
        Ok(data) => match data
            .into_iter()
            .find(|m| m["id"].as_str() == Some(model.as_str()))
        {
            Some(item) => Json(item).into_response(),
            None => openai_error(ApiError::with_message(Code::NotFound, "Model not found.")),
        },
        Err(e) => openai_error(e),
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum EmbedEncoding {
    Float,
    Base64,
}

fn encode_embedding_base64(vec: &[f32]) -> Result<String, ApiError> {
    let mut bytes = Vec::with_capacity(vec.len().saturating_mul(4));
    for &f in vec {
        if !f.is_finite() {
            return Err(ApiError::new(Code::UpstreamFailed));
        }
        bytes.extend_from_slice(&f.to_le_bytes());
    }
    Ok(B64.encode(bytes))
}

/// `POST /v1/embeddings`: OpenAI-compatible embeddings endpoint (`float` or IEEE 754 LE `base64`).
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
    let encoding = match parsed.encoding_format.as_deref() {
        None | Some("float") => EmbedEncoding::Float,
        Some("base64") => EmbedEncoding::Base64,
        Some(_) => {
            return openai_error(
                ApiError::validation("encoding_format must be float or base64.").field("encoding_format"),
            );
        }
    };
    let mut inputs = match parsed.input {
        EmbedInput::Single(s) => vec![s],
        EmbedInput::Many(v) => v,
    };
    let limits = &state.kernel.config.limits;
    let chars: usize = inputs.iter().map(|s| s.chars().count()).sum();
    if inputs.is_empty() || inputs.len() > limits.model_max_items || chars > limits.model_max_input_chars {
        return openai_error(
            ApiError::validation(format!(
                "Send 1 to {} inputs within {} characters total.",
                limits.model_max_items, limits.model_max_input_chars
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
    // Fingerprint original unredacted inputs; preserve legacy 2-tuple hash for default float
    // requests without explicit dimensions so in-flight retries never 409 across rollout.
    let input_bytes = if encoding == EmbedEncoding::Float && parsed.dimensions.is_none() {
        serde_json::to_vec(&(&parsed.model, &inputs))
    } else {
        let fmt = match encoding {
            EmbedEncoding::Float => "float",
            EmbedEncoding::Base64 => "base64",
        };
        serde_json::to_vec(&(&parsed.model, &inputs, parsed.dimensions, fmt))
    };
    let input_bytes = match input_bytes {
        Ok(b) => b,
        Err(e) => {
            return openai_error(
                requests::refused(&state.kernel.db, &state.metrics, &ask, ApiError::internal(e)).await,
            );
        }
    };
    let raw_input_hash = sha256_hex(input_bytes);
    let idem_key = if headers.contains_key("idempotency-key") {
        match paid::key(&state, &headers) {
            Ok(k) => Some(k),
            Err(e) => {
                return openai_error(requests::refused(&state.kernel.db, &state.metrics, &ask, e).await);
            }
        }
    } else {
        None
    };
    // Authorize and check existing idempotency keys BEFORE evaluating guardrails so an
    // unauthorized caller cannot probe policies and retries never accumulate false hits or locks;
    // paid::admit_with_key re-checks inside its reservation tx.
    let mut auth_conn = match state.kernel.db.acquire().await {
        Ok(c) => c,
        Err(e) => {
            return openai_error(
                requests::refused(&state.kernel.db, &state.metrics, &ask, ApiError::from(e)).await,
            );
        }
    };
    let snap = match kernel::authz::authorize(
        &mut auth_conn,
        ask.principal,
        ask.app,
        ask.resource,
        Operation::ModelEmbed,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            drop(auth_conn);
            return openai_error(requests::refused(&state.kernel.db, &state.metrics, &ask, e).await);
        }
    };
    drop(auth_conn);
    let expected_hash = idem_key.as_ref().map(|k| {
        crate::accounting::request_hash(
            k,
            Operation::ModelEmbed.as_str(),
            &raw_input_hash,
            ask.resource,
            snap.resource_revision,
        )
    });
    if let (Some(k), Some(eh)) = (&idem_key, expected_hash.as_deref()) {
        match crate::guardrails::prepared::check_duplicate_admitted(
            &state.kernel.db,
            &state.metrics,
            &ask,
            k,
            eh,
        )
        .await
        {
            Ok(Some(dup)) => return dup,
            Ok(None) => {}
            Err(e) => {
                return openai_error(requests::refused(&state.kernel.db, &state.metrics, &ask, e).await);
            }
        }
    }
    let pending_hits = match crate::guardrails::prepared::prepare_or_recheck_texts(
        &state.kernel.db,
        &state.metrics,
        &ask,
        idem_key.as_ref().zip(expected_hash.as_deref()),
        &mut inputs,
    )
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(dup)) => return dup,
        Err(e) => return openai_error(requests::refused(&state.kernel.db, &state.metrics, &ask, e).await),
    };
    // Redaction can expand inputs; re-check the size cap before admission.
    let post_chars: usize = inputs.iter().map(|s| s.chars().count()).sum();
    if post_chars > limits.model_max_input_chars {
        let err = ApiError::validation(format!(
            "Send 1 to {} inputs within {} characters total.",
            limits.model_max_items, limits.model_max_input_chars
        ))
        .field("input");
        return openai_error(requests::refused(&state.kernel.db, &state.metrics, &ask, err).await);
    }
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelEmbed,
        input_hash: raw_input_hash,
        input_tokens: text_tokens(inputs.iter().map(String::as_str)),
        max_tokens: 0,
        idempotency_scope: None,
        failover_from: None,
        pending_hits: Some(&pending_hits),
    };
    let dims = parsed.dimensions;
    let check = |m: &crate::config::ModelConfig, _| capabilities::check_embed(m, dims);
    let admit_res = match &idem_key {
        Some(k) => paid::admit_with_key(&state, &ask, k, spec, check).await,
        None => paid::admit_with_optional_key(&state, &ask, &headers, spec, check).await,
    };
    let (paid, _) = match admit_res {
        Ok(v) => v,
        Err(e) => return openai_error(requests::refused(&state.kernel.db, &state.metrics, &ask, e).await),
    };
    let ticket = match paid.ticket(&state, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return *duplicate,
    };
    match embed::run(&state, ticket, inputs, EmbedPurpose::Document, true).await {
        Ok(out) => {
            let mut data = Vec::with_capacity(out.result.vectors.len());
            for (index, embedding) in out.result.vectors.into_iter().enumerate() {
                let encoded = match encoding {
                    EmbedEncoding::Float => {
                        if !embedding.iter().all(|f| f.is_finite()) {
                            return openai_error(ApiError::new(Code::UpstreamFailed));
                        }
                        json!(embedding)
                    }
                    EmbedEncoding::Base64 => match encode_embedding_base64(&embedding) {
                        Ok(s) => json!(s),
                        Err(e) => return openai_error(e),
                    },
                };
                data.push(json!({
                    "object": "embedding",
                    "embedding": encoded,
                    "index": index,
                }));
            }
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

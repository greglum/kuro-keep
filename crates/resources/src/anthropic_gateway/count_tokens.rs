//! `POST /v1/messages/count_tokens`: local token estimate, no upstream call and no paid row.

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{ApiError, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx};
use serde_json::{Value, json};

use super::{anthropic_error, parse};
use crate::{accounting::chat_input_tokens, gateway_dispatch, routing, state::State};

pub async fn count_tokens(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !key.allows(Operation::ModelGenerate) {
        return anthropic_error(ApiError::with_message(
            Code::Forbidden,
            "This API key lacks the model.generate scope.",
        ));
    }
    if let Err(e) = parse::validate_anthropic_version(&headers) {
        return anthropic_error(e);
    }
    if let Err(e) = gateway_dispatch::check_app_access(&state, &key).await {
        return anthropic_error(e);
    }
    let prepared = match with_count_max_tokens(&body) {
        Ok(bytes) => bytes,
        Err(e) => return anthropic_error(e),
    };
    let parsed = match parse::parse_and_prepare(&state, &key.app_id, &headers, &prepared).await {
        Ok(p) => p,
        Err(e) => return anthropic_error(e),
    };
    let plan = match routing::runtime::resolve_authorized_candidates(
        &state.kernel.db,
        &key.app_id,
        key.principal.id,
        &parsed.model,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return anthropic_error(e),
    };
    if plan.targets.is_empty() {
        return anthropic_error(ApiError::new(Code::Forbidden));
    }
    let input_tokens = chat_input_tokens(
        parsed.system.as_deref(),
        &parsed.messages,
        &parsed.tools,
        parsed.tool_choice.as_ref(),
        None,
    );
    let resp = Json(json!({ "input_tokens": input_tokens.max(0) })).into_response();
    crate::gateway_meta::apply(
        resp,
        crate::gateway_meta::Stamp::from_key(ctx.id, &key, plan.route_id.as_deref(), None),
    )
}

fn with_count_max_tokens(body: &[u8]) -> Result<Vec<u8>, ApiError> {
    let raw_str = crate::model::tools::check_raw_json_body(body, crate::model::tools::MAX_RAW_JSON_DEPTH)?;
    let mut value: Value = serde_json::from_str(raw_str)
        .map_err(|_| ApiError::validation("Invalid JSON body for count_tokens."))?;
    let Some(obj) = value.as_object_mut() else {
        return Err(ApiError::validation("count_tokens body must be a JSON object."));
    };
    if !obj.contains_key("max_tokens") || obj.get("max_tokens").is_some_and(Value::is_null) {
        obj.insert("max_tokens".to_owned(), json!(1));
    }
    serde_json::to_vec(&value).map_err(ApiError::internal)
}

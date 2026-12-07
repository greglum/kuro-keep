//! `POST /v1/messages/count_tokens`: local token estimate, no upstream call and no paid row.

use axum::{
    Json,
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use kernel::{ApiError, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx};
use serde_json::json;

use super::{anthropic_error, parse};
use crate::{accounting::chat_input_tokens, gateway_dispatch, routing, state::State};

pub async fn count_tokens(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    key: ApiKeyAuth,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let apply_meta = |resp: Response, route_id: Option<&str>| {
        crate::gateway_meta::apply(
            resp,
            crate::gateway_meta::Stamp::from_key(ctx.id, &key, route_id, None),
        )
    };
    if !key.allows(Operation::ModelGenerate) {
        return apply_meta(
            anthropic_error(ApiError::with_message(
                Code::Forbidden,
                "This API key lacks the model.generate scope.",
            )),
            None,
        );
    }
    if let Err(e) = parse::validate_anthropic_version(&headers) {
        return apply_meta(anthropic_error(e), None);
    }
    if let Err(e) = gateway_dispatch::check_app_access(&state, &key).await {
        return apply_meta(anthropic_error(e), None);
    }
    let parsed = match parse::parse_and_prepare(&state, &key.app_id, &headers, &body, Some(1)).await {
        Ok(p) => p,
        Err(e) => return apply_meta(anthropic_error(e), None),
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
        Err(e) => return apply_meta(anthropic_error(e), None),
    };
    if plan.targets.is_empty() {
        return apply_meta(anthropic_error(ApiError::new(Code::Forbidden)), None);
    }
    let input_tokens = chat_input_tokens(
        parsed.system.as_deref(),
        &parsed.messages,
        &parsed.tools,
        parsed.tool_choice.as_ref(),
        None,
    );
    let resp = Json(json!({ "input_tokens": input_tokens.max(0) })).into_response();
    apply_meta(resp, plan.route_id.as_deref())
}

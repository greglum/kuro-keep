//! Governed MCP model generation tool execution (`model__*`).

use axum::http::HeaderMap;
use kernel::{api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, sha256_hex};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::tools::{RpcErr, api_err_to_tool_or_rpc, tool_result};
use crate::{
    accounting::chat_tokens,
    capabilities,
    config::ResourceConfig,
    generate::{self, StreamMsg},
    guardrails::{
        engine::EvalStage,
        runtime::{
            MAX_BUFFERED_OUTPUT_BYTES, OutputVerdict, evaluate_input, evaluate_output_with_policies,
            load_policies,
        },
    },
    model::{GenerateRequest, Message, Role},
    paid::{self, Spec},
    requests::{self, Ask},
    state::State,
};

pub(crate) async fn call_model_tool(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    resource: &str,
    args: Map<String, Value>,
) -> Result<Value, RpcErr> {
    if !key.allows(Operation::ModelGenerate) {
        return Err(RpcErr::forbidden("This API key lacks the model.generate scope."));
    }
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RpcErr::invalid_params("prompt is required."))?
        .to_owned();
    let mut system = match args.get("system") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| RpcErr::invalid_params("system must be a string."))?
                .to_owned(),
        ),
    };
    let limits = &state.kernel.config.limits;
    let max_tokens = match args.get("max_tokens") {
        None => limits.model_max_output_tokens.min(1024),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n >= 1 && *n <= limits.model_max_output_tokens)
            .ok_or_else(|| RpcErr::invalid_params("max_tokens is out of range."))?,
    };
    let mut messages = vec![Message {
        role: Role::User,
        content: prompt,
    }];
    let total_chars: usize = messages.iter().map(|m| m.content.chars().count()).sum::<usize>()
        + system.as_ref().map_or(0, |s| s.chars().count());
    if total_chars > limits.model_max_input_chars {
        return Err(RpcErr::invalid_params(format!(
            "Prompt text exceeds {} characters.",
            limits.model_max_input_chars
        )));
    }
    let hash_bytes = serde_json::to_vec(&(resource, &system, &messages, max_tokens))
        .map_err(|e| RpcErr::internal(format!("hash serialization failed: {e}")))?;
    if let Err(e) = evaluate_input(
        &state.kernel.db,
        ctx.id,
        &key.app_id,
        key.principal.id,
        Some(key.id),
        &mut system,
        &mut messages,
    )
    .await
    {
        return api_err_to_tool_or_rpc(e);
    }

    let output_policies = match load_policies(&state.kernel.db, Some(&key.app_id), EvalStage::Output).await {
        Ok(p) => p,
        Err(e) => return api_err_to_tool_or_rpc(e),
    };

    let ask = Ask {
        ctx,
        app: &key.app_id,
        principal: key.principal.id,
        resource,
        op: Operation::ModelGenerate,
        api_key_id: Some(key.id),
        key_monthly_budget_micros: key.monthly_budget_micros,
        key_tpm_limit: key.tpm_limit,
    };
    let spec = Spec {
        resource,
        op: Operation::ModelGenerate,
        input_hash: sha256_hex(hash_bytes),
        input_tokens: chat_tokens(
            messages
                .iter()
                .map(|m| m.content.as_str())
                .chain(system.as_deref()),
        ),
        max_tokens,
        idempotency_scope: None,
        failover_from: None,
    };
    let check =
        |m: &crate::config::ModelConfig, shape| capabilities::check_generate(m, shape, None, max_tokens);
    let (paid, admitted) =
        match paid::admit_with_optional_key(state, &ask, &HeaderMap::new(), spec, check).await {
            Ok(v) => v,
            Err(e) => return api_err_to_tool_or_rpc(requests::refused(&state.kernel.db, &ask, e).await),
        };
    let ticket = match paid.ticket(&state.kernel.db, ctx.id).await {
        Ok(t) => t,
        Err(_) => return Err(RpcErr::internal("unexpected idempotency replay")),
    };
    let req_id = ticket.request_id;
    let upstream_model = match &admitted.config {
        ResourceConfig::Model(m) => m.generate.as_ref().map(|g| g.model.clone()).unwrap_or_default(),
        _ => resource.to_owned(),
    };
    let req = GenerateRequest {
        model: upstream_model,
        system,
        messages,
        max_tokens,
        request_hash: ticket.request_hash.clone(),
        response_schema: None,
        provider_options: None,
    };
    let (tx, mut rx) = mpsc::channel::<StreamMsg>(64);
    state
        .tracker
        .spawn(generate::own_stream(state.clone(), ticket, req, json!({}), tx));

    let mut content = String::new();
    let mut input_tokens = 0i64;
    let mut output_tokens = 0i64;
    while let Some(msg) = rx.recv().await {
        match msg {
            StreamMsg::Start(_) => {}
            StreamMsg::Delta(chunk) => {
                if !output_policies.is_empty()
                    && content.len().saturating_add(chunk.len()) > MAX_BUFFERED_OUTPUT_BYTES
                {
                    let msg = "Response exceeded guardrail buffer limit.".to_owned();
                    return Ok(tool_result(
                        msg.clone(),
                        json!({ "error": { "code": "content_filter", "message": msg } }),
                        true,
                    ));
                }
                content.push_str(&chunk);
            }
            StreamMsg::Usage {
                input_tokens: i,
                output_tokens: o,
                ..
            } => {
                input_tokens = i.unwrap_or(0);
                output_tokens = o.unwrap_or(0);
            }
            StreamMsg::Done { .. } => {
                return match evaluate_output_with_policies(
                    &state.kernel.db,
                    req_id,
                    &key.app_id,
                    key.principal.id,
                    Some(key.id),
                    &output_policies,
                    &content,
                )
                .await
                {
                    Ok(OutputVerdict::Allow(safe)) => {
                        let structured = json!({
                            "request_id": req_id,
                            "model": resource,
                            "content": safe,
                            "usage": {
                                "input_tokens": input_tokens,
                                "output_tokens": output_tokens,
                            },
                        });
                        Ok(tool_result(safe, structured, false))
                    }
                    Ok(OutputVerdict::Block(msg)) => Ok(tool_result(
                        msg.clone(),
                        json!({ "error": { "code": "content_filter", "message": msg } }),
                        true,
                    )),
                    Err(e) => api_err_to_tool_or_rpc(e),
                };
            }
            StreamMsg::Error { code, .. } => {
                let msg = format!("upstream model failed: {code}");
                return Ok(tool_result(
                    msg.clone(),
                    json!({ "error": { "code": code, "message": msg } }),
                    true,
                ));
            }
        }
    }
    Ok(tool_result(
        "Model stream ended unexpectedly.".into(),
        json!({ "error": { "code": "upstream_failed", "message": "Model stream ended unexpectedly." } }),
        true,
    ))
}

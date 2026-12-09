//! Governed MCP model generation tool execution (`model__*`).

use std::collections::VecDeque;

use axum::http::HeaderMap;
use kernel::{api_key::ApiKeyAuth, authz::Operation, context::RequestCtx, sha256_hex};
use serde_json::{Map, Value, json};

use super::tools::{RpcErr, api_err_to_tool_or_rpc, tool_result};
use crate::{
    accounting::chat_tokens,
    capabilities, generate,
    guardrails::{
        output::{CollectedOutput, OutputGuardRef, collect_guarded_stream},
        prepared::{GuardCaller, GuardInput, prepare_input},
    },
    model::{Message, Role},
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
    let mut messages = vec![Message::text(Role::User, prompt)];
    let total_chars: usize = messages.iter().map(|m| m.content.chars().count()).sum::<usize>()
        + system.as_ref().map_or(0, |s| s.chars().count());
    if total_chars > limits.model_max_input_chars {
        return Err(RpcErr::invalid_params(format!(
            "Prompt text exceeds {} characters.",
            limits.model_max_input_chars
        )));
    }
    let ask = Ask::for_api_key(ctx, key, resource, Operation::ModelGenerate);
    // Authorize before evaluating guardrails so an unauthorized caller cannot probe policies
    // or accumulate hits/lockouts; paid::admit_with_optional_key re-checks inside its tx.
    {
        let mut auth_conn = match state.kernel.db.acquire().await {
            Ok(c) => c,
            Err(e) => return api_err_to_tool_or_rpc(kernel::ApiError::from(e)),
        };
        if let Err(e) =
            kernel::authz::authorize(&mut auth_conn, ask.principal, ask.app, ask.resource, ask.op).await
        {
            drop(auth_conn);
            return api_err_to_tool_or_rpc(
                requests::refused(&state.kernel.db, &state.metrics, &ask, e).await,
            );
        }
    }
    let hash_bytes = serde_json::to_vec(&(resource, &system, &messages, max_tokens)).map_err(|e| {
        tracing::warn!(error = %e, "MCP hash serialization failed");
        RpcErr::internal("Internal request preparation error.")
    })?;
    let pending_hits = match prepare_input(
        state,
        GuardCaller::from_ask(&ask),
        GuardInput {
            system: &mut system,
            system_segments: &mut [],
            messages: &mut messages,
            tools: &mut [],
            response_format: None,
        },
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            return api_err_to_tool_or_rpc(
                requests::refused(&state.kernel.db, &state.metrics, &ask, e).await,
            );
        }
    };
    let post_chars: usize = messages.iter().map(|m| m.content.chars().count()).sum::<usize>()
        + system.as_ref().map_or(0, |s| s.chars().count());
    if post_chars > limits.model_max_input_chars {
        let err = kernel::ApiError::validation(format!(
            "Prompt text exceeds {} characters.",
            limits.model_max_input_chars
        ));
        return api_err_to_tool_or_rpc(requests::refused(&state.kernel.db, &state.metrics, &ask, err).await);
    }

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
        pending_hits: Some(&pending_hits),
    };
    let check =
        |m: &crate::config::ModelConfig, shape| capabilities::check_generate(m, shape, None, max_tokens);
    let (paid, admitted) =
        match paid::admit_with_optional_key(state, &ask, &HeaderMap::new(), spec, check).await {
            Ok(v) => v,
            Err(e) => {
                return api_err_to_tool_or_rpc(
                    requests::refused(&state.kernel.db, &state.metrics, &ask, e).await,
                );
            }
        };
    let ticket = match paid.ticket(state, ctx.id).await {
        Ok(t) => t,
        Err(_) => return Err(RpcErr::internal("unexpected idempotency replay")),
    };
    let req_id = ticket.request_id;
    let (_, mut rx, abort) = generate::spawn_model_stream(
        state,
        generate::StreamLaunch {
            ticket,
            config: &admitted.config,
            fallback_model: resource,
            system,
            messages,
            max_tokens,
            provider_options: None,
            tool_params: crate::model::tools::ToolParams::default(),
            start: json!({}),
            buffer: 64,
            pre_dispatch_cancel: None,
            chain_guard: None,
            probe_guard: None,
        },
    );
    let mut pending = VecDeque::new();
    let guard = OutputGuardRef {
        db: &state.kernel.db,
        metrics: &state.metrics,
        request_id: req_id,
        app_id: &key.app_id,
        principal_id: key.principal.id,
        api_key_id: Some(key.id),
        policies: &pending_hits.output_policies,
        response_format: None,
        abort: Some(&abort),
    };
    match collect_guarded_stream(&mut rx, &mut pending, guard).await {
        CollectedOutput::Ok {
            content,
            finish_reason,
            input_tokens,
            output_tokens,
            ..
        } => {
            let mut structured = json!({
                "request_id": req_id,
                "model": resource,
                "content": content,
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                },
            });
            if let Some(reason) = finish_reason {
                structured["finish_reason"] = json!(reason);
            }
            Ok(tool_result(content, structured, false))
        }
        CollectedOutput::Blocked(msg) => Ok(tool_result(
            msg.clone(),
            json!({ "error": { "code": "content_filter", "message": msg } }),
            true,
        )),
        CollectedOutput::BufferLimitExceeded => {
            let msg = "Response exceeded guardrail buffer limit.".to_owned();
            Ok(tool_result(
                msg.clone(),
                json!({ "error": { "code": "content_filter", "message": msg } }),
                true,
            ))
        }
        CollectedOutput::GuardrailError(e) => api_err_to_tool_or_rpc(e),
        CollectedOutput::StreamError(code) => {
            let msg = format!("upstream model failed: {code}");
            Ok(tool_result(
                msg.clone(),
                json!({ "error": { "code": code, "message": msg } }),
                true,
            ))
        }
        CollectedOutput::UnexpectedEof => Ok(tool_result(
            "Model stream ended unexpectedly.".into(),
            json!({ "error": { "code": "upstream_failed", "message": "Model stream ended unexpectedly." } }),
            true,
        )),
    }
}

//! `POST /_mw/api/v1/models/{resource}/generate`: SSE generation with one owner task per
//! request. Events: `start`, `delta`*, `usage`, then exactly one `done` or `error`.
//! The owner records the terminal state and usage even when the client is gone.
//! Only the response headers fall under the server's request timeout; the stream is bounded
//! by the model deadline.

#[path = "generate_owner.rs"]
mod owner;

use std::{collections::VecDeque, convert::Infallible};

use axum::{
    body::Bytes,
    extract::State as AxState,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use kernel::{
    ApiError, ApiResult, PathArgs,
    authz::Operation,
    context::{AppSession, RequestCtx},
    sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    accounting::chat_tokens,
    capabilities::{self, ProviderOptions},
    config::ResourceConfig,
    guardrails::{
        output::{OutputGuardCtx, guard_stream},
        prepared::{GuardInput, check_duplicate_admitted, prepare_or_recheck_parts},
    },
    model::{GenerateRequest, Message, Role, StreamMsg, tools::ToolParams},
    paid::{self, Spec, Ticket},
    requests::{self, Ask},
    state::State,
};

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GenerateBody {
    #[serde(default)]
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    /// Namespaced provider options; left out of the serialized body when absent, so the input
    /// hash of a body without them is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<ProviderOptions>,
}

/// Events buffered per client. A full buffer for longer than `stall` stops sending to that
/// client; the provider stream is still read to its end so usage settles.
pub(crate) const BUFFER: usize = 16;

/// Upstream model identifier from a model resource config, falling back to `fallback`.
pub(crate) fn upstream_model_name(config: &ResourceConfig, fallback: &str) -> String {
    match config {
        ResourceConfig::Model(m) => m.generate.as_ref().map(|g| g.model.clone()).unwrap_or_default(),
        _ => fallback.to_owned(),
    }
}

/// Parameters to launch a tracked `own_stream` task for a paid model ticket.
pub(crate) struct StreamLaunch<'a> {
    pub ticket: Ticket,
    pub config: &'a ResourceConfig,
    pub fallback_model: &'a str,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    pub provider_options: Option<ProviderOptions>,
    pub tool_params: ToolParams,
    pub start: Value,
    pub buffer: usize,
    pub pre_dispatch_cancel: Option<CancellationToken>,
    pub chain_guard: Option<crate::responses_gateway::store::ResponseChainGuard>,
    pub probe_guard: Option<crate::routing::health::HalfOpenProbeGuard>,
}

/// Launch a tracked `own_stream` task for a paid model ticket.
pub(crate) fn spawn_model_stream(
    state: &State,
    launch: StreamLaunch<'_>,
) -> (String, mpsc::Receiver<StreamMsg>, crate::model::StreamAbort) {
    let mut ticket = launch.ticket;
    ticket.trace = ticket.trace.child();
    let trace = state.telemetry.outbound_trace(&ticket.trace);
    let model = upstream_model_name(launch.config, launch.fallback_model);
    let req = GenerateRequest {
        model: model.clone(),
        system: launch.system,
        messages: launch.messages,
        max_tokens: launch.max_tokens,
        request_hash: ticket.request_hash.clone(),
        response_format: launch.tool_params.response_format,
        provider_options: launch.provider_options,
        tools: launch.tool_params.tools,
        tool_choice: launch.tool_params.tool_choice,
        parallel_tool_calls: launch.tool_params.parallel_tool_calls,
        trace,
        cache: launch.tool_params.cache,
        sampling: launch.tool_params.sampling,
    };
    let (tx, rx) = mpsc::channel::<StreamMsg>(launch.buffer);
    let abort = crate::model::StreamAbort::default();
    state.tracker.spawn(owner::own_stream(
        state.clone(),
        owner::StreamOwnerArgs {
            ticket,
            req,
            start: launch.start,
            tx,
            pre_dispatch_cancel: launch.pre_dispatch_cancel,
            chain_guard: launch.chain_guard,
            probe_guard: launch.probe_guard,
            abort: abort.clone(),
        },
    ));
    (model, rx, abort)
}

#[utoipa::path(post, path = "/_mw/api/v1/models/{resource}/generate", tag = "models", params(("resource" = String, Path), ("Idempotency-Key" = String, Header, description = "v1.<unix_seconds>.<16-128 URL-safe characters>")), request_body = GenerateBody, responses((status = 200, description = "Server-sent events: start, delta*, usage (with native), then done (finish_reason, native) or error", content_type = "text/event-stream", body = String), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn handler(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    app: AppSession,
    PathArgs(resource): PathArgs<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ask = Ask::for_app_session(&ctx, &app, &resource, Operation::ModelGenerate);
    let req = match admit(&state, &ask, &headers, &body).await {
        Ok(AdmitOutcome::Ready(r)) => r,
        Ok(AdmitOutcome::Duplicate(dup)) => return dup,
        Err(e) => {
            return requests::refused(&state.kernel.db, &state.metrics, &ask, e)
                .await
                .into_response();
        }
    };
    let ticket = match req.paid.ticket(&state, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return *duplicate,
    };
    let request_id = ticket.request_id;
    let model = upstream_model_name(&req.admitted.config, "");
    let start = json!({
        "request_id": request_id,
        "model": model,
        "release": req.admitted.release,
        "resource_revision": ticket.revision,
    });
    let (_, rx, abort) = spawn_model_stream(
        &state,
        StreamLaunch {
            ticket,
            config: &req.admitted.config,
            fallback_model: "",
            system: req.parsed.system,
            messages: req.parsed.messages,
            max_tokens: req.parsed.max_tokens,
            provider_options: req.parsed.provider_options,
            tool_params: ToolParams::default(),
            start,
            buffer: BUFFER,
            pre_dispatch_cancel: None,
            chain_guard: None,
            probe_guard: None,
        },
    );
    let stream = guard_stream(
        rx,
        VecDeque::new(),
        OutputGuardCtx {
            db: state.kernel.db.clone(),
            metrics: state.metrics.clone(),
            request_id,
            app_id: app.app_id,
            principal_id: app.session.principal.id,
            api_key_id: None,
            policies: req.output_policies,
            response_format: None,
            abort: Some(abort),
        },
    )
    .filter_map(|ev| async move { crate::sse::guarded_to_sse(ev).map(Ok::<_, Infallible>) });
    crate::sse::response(stream)
}

struct AdmittedGenerate {
    paid: paid::Paid,
    parsed: GenerateBody,
    admitted: requests::Admitted,
    output_policies: std::sync::Arc<[crate::guardrails::engine::PolicySpec]>,
}

enum AdmitOutcome {
    Ready(Box<AdmittedGenerate>),
    Duplicate(Response),
}

fn check_input_chars(body: &GenerateBody, max_chars: usize) -> ApiResult<()> {
    let chars: usize = body
        .messages
        .iter()
        .map(|m| m.content.chars().count())
        .sum::<usize>()
        + body.system.as_ref().map_or(0, |s| s.chars().count());
    if chars > max_chars {
        return Err(ApiError::validation("too many messages or too much input")
            .field("/messages")
            .fix(format!(
                "Keep system and message text within {max_chars} characters in all."
            )));
    }
    Ok(())
}

async fn admit(state: &State, ask: &Ask<'_>, headers: &HeaderMap, body: &Bytes) -> ApiResult<AdmitOutcome> {
    let limits = &state.kernel.config.limits;
    let mut parsed: GenerateBody = crate::body::parse(body, "generate")?;
    if parsed.messages.is_empty() || parsed.messages.len() > limits.model_max_items {
        return Err(ApiError::validation("too many messages or too much input")
            .field("/messages")
            .fix(format!("Send 1 to {} messages.", limits.model_max_items)));
    }
    if parsed.messages.iter().any(|m| {
        m.role == Role::Tool || !m.tool_calls.is_empty() || m.tool_call_id.is_some() || m.tool_name.is_some()
    }) {
        return Err(ApiError::validation(
            "tool messages and tool_calls are only supported on /v1/chat/completions",
        )
        .field("/messages"));
    }
    check_input_chars(&parsed, limits.model_max_input_chars)?;
    if parsed.max_tokens == 0 || parsed.max_tokens > limits.model_max_output_tokens {
        return Err(ApiError::validation("max_tokens is outside the allowed range")
            .field("/max_tokens")
            .fix(format!(
                "Use a max_tokens from 1 to {}.",
                limits.model_max_output_tokens
            )));
    }
    let raw_input_hash = sha256_hex(serde_json::to_vec(&parsed).map_err(ApiError::internal)?);
    let key = paid::key(state, headers)?;
    // Authorize and check existing idempotency keys BEFORE evaluating guardrails so an
    // unauthorized caller cannot probe policies and retries never accumulate false hits or locks;
    // paid::admit_with_key re-checks inside the reservation tx.
    let snap = {
        let mut auth_conn = state.kernel.db.acquire().await?;
        kernel::authz::authorize(
            &mut auth_conn,
            ask.principal,
            ask.app,
            ask.resource,
            Operation::ModelGenerate,
        )
        .await?
    };
    let expected_hash = crate::accounting::request_hash(
        &key,
        Operation::ModelGenerate.as_str(),
        &raw_input_hash,
        ask.resource,
        snap.resource_revision,
    );
    if let Some(dup) =
        check_duplicate_admitted(&state.kernel.db, &state.metrics, ask, &key, &expected_hash).await?
    {
        return Ok(AdmitOutcome::Duplicate(dup));
    }
    let pending_hits = match prepare_or_recheck_parts(
        &state.kernel.db,
        &state.metrics,
        &state.guardrail_cache,
        ask,
        Some((&key, &expected_hash)),
        GuardInput {
            system: &mut parsed.system,
            system_segments: &mut [],
            messages: &mut parsed.messages,
            tools: &mut [],
            response_format: None,
        },
    )
    .await?
    {
        Ok(p) => p,
        Err(dup) => return Ok(AdmitOutcome::Duplicate(dup)),
    };
    check_input_chars(&parsed, limits.model_max_input_chars)?;
    let output_policies = pending_hits.output_policies.clone();
    let spec = Spec {
        resource: ask.resource,
        op: Operation::ModelGenerate,
        input_hash: raw_input_hash,
        input_tokens: chat_tokens(
            parsed
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .chain(parsed.system.as_deref()),
        ),
        max_tokens: parsed.max_tokens,
        idempotency_scope: None,
        failover_from: None,
        pending_hits: Some(&pending_hits),
    };
    let (options, max_tokens) = (parsed.provider_options.as_ref(), parsed.max_tokens);
    let check =
        |m: &crate::config::ModelConfig, shape| capabilities::check_generate(m, shape, options, max_tokens);
    let (paid, admitted) = paid::admit_with_key(state, ask, &key, spec, check).await?;
    Ok(AdmitOutcome::Ready(Box::new(AdmittedGenerate {
        paid,
        parsed,
        admitted,
        output_policies,
    })))
}

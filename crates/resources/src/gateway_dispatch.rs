//! Shared model gateway dispatch: app access checks, route authorization, pre-guardrail
//! idempotency replay checks, input guardrails with atomic hit recording, post-redaction size
//! caps, output policy loading, capability-filtered failover, and stream initialization across
//! `/v1/chat/completions`, `/v1/messages`, and `/v1/responses`.

use std::{collections::VecDeque, sync::Arc};

use axum::{http::HeaderMap, response::Response};
use kernel::{ApiError, ApiResult, Code, api_key::ApiKeyAuth, authz::Operation, context::RequestCtx};
use serde_json::json;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    accounting::{IdemKey, chat_input_tokens},
    capabilities::{self, ProviderOptions},
    generate,
    guardrails::{
        engine::PolicySpec,
        prepared::{GuardInput, PendingInputHits, check_duplicate_admitted, prepare_or_recheck_parts},
    },
    model::{
        Message, ResponseFormat, StreamMsg, ToolChoice, ToolDefinition,
        cache::{CacheBreakpoints, forwards_breakpoints, keep_system_marks},
    },
    openai_gateway::stream::error_from_stream_code,
    paid::{self, Spec},
    requests::{self, Ask},
    responses_gateway::store::ResponseChainGuard,
    routing,
    state::State,
};

/// Refuse with `Forbidden` when the key's principal no longer has access to its app. Gateways
/// call this before resolving prompts so non-members cannot probe prompt ids or versions.
pub(crate) async fn check_app_access(state: &State, key: &ApiKeyAuth) -> ApiResult<()> {
    let mut conn = state.kernel.db.acquire().await?;
    if kernel::authz::has_app_access(&mut conn, key.principal.id, &key.app_id).await? {
        Ok(())
    } else {
        Err(ApiError::new(Code::Forbidden))
    }
}

pub(crate) struct GatewayDispatchInput {
    pub model: String,
    pub system: Option<String>,
    pub system_segments: Vec<String>,
    /// Prompt-cache breakpoints. System ones are byte offsets in `system`, which `execute` moves
    /// into the redacted text after guardrails scanned it, exactly as without breakpoints.
    pub cache: CacheBreakpoints,
    pub chain_guard: Option<ResponseChainGuard>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: Option<ResponseFormat>,
    pub provider_options: Option<ProviderOptions>,
    pub max_tokens: u32,
    pub stream: bool,
    pub raw_input_hash: String,
    pub has_tool_history: bool,
    pub sampling: crate::model::sampling::SamplingParams,
}

impl GatewayDispatchInput {
    /// The breakpoints one target receives: none for a resource without a positive cache-write rate.
    /// Every target receives the same system text either way.
    fn cache_for(&self, config: &crate::config::ResourceConfig) -> CacheBreakpoints {
        let pricing = match config {
            crate::config::ResourceConfig::Model(m) => m.pricing.as_ref(),
            _ => None,
        };
        if forwards_breakpoints(pricing) {
            self.cache.clone()
        } else {
            CacheBreakpoints::default()
        }
    }

    /// Message, system, tool, and schema characters, recounted because redaction can expand input.
    fn total_chars(&self, max_chars: usize) -> ApiResult<usize> {
        let tool_chars =
            crate::model::tools::validate_tools(&self.tools, self.tool_choice.as_ref(), max_chars)?;
        let format_chars = match &self.response_format {
            Some(ResponseFormat::JsonSchema(rs)) => {
                rs.name.chars().count()
                    + rs.description.as_ref().map_or(0, |d| d.chars().count())
                    + rs.schema.to_string().chars().count()
            }
            _ => 0,
        };
        Ok(self.messages.iter().map(Message::char_count).sum::<usize>()
            + self.system.as_ref().map_or(0, |s| s.chars().count())
            + tool_chars
            + format_chars)
    }
}

pub(crate) enum DispatchResult {
    Ready {
        rx: mpsc::Receiver<StreamMsg>,
        pending: VecDeque<StreamMsg>,
        req_id: Uuid,
        target_model: String,
        route_id: Option<String>,
        output_policies: Arc<[PolicySpec]>,
        /// Post-redaction estimate that every target attempt reserved against.
        estimated_input_tokens: i64,
        abort: crate::model::StreamAbort,
    },
    Duplicate(Response),
    Refused(ApiError),
}

enum TargetAttempt {
    Ready {
        rx: mpsc::Receiver<StreamMsg>,
        pending: VecDeque<StreamMsg>,
        req_id: Uuid,
        abort: crate::model::StreamAbort,
    },
    Retry {
        err: ApiError,
        released_req_id: Option<Uuid>,
    },
    Fatal(ApiError),
    Duplicate(Response),
}

struct Target<'a> {
    model: &'a str,
    route_scope: Option<&'a str>,
    route_id: Option<&'a str>,
    parent_request_id: Option<Uuid>,
    failover_from: Option<Uuid>,
    idem_key: Option<&'a IdemKey>,
    input_tokens: i64,
    probe_guard: Option<routing::health::HalfOpenProbeGuard>,
}

async fn try_target(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    headers: &HeaderMap,
    input: &GatewayDispatchInput,
    target: Target<'_>,
    pending_hits: &mut Option<PendingInputHits>,
) -> TargetAttempt {
    let Target {
        model: target_model,
        route_scope,
        route_id,
        parent_request_id,
        failover_from,
        idem_key,
        input_tokens,
        probe_guard,
    } = target;
    let ask = Ask {
        route_id,
        parent_request_id,
        ..Ask::for_api_key(ctx, key, target_model, Operation::ModelGenerate)
    };
    let spec = Spec {
        resource: target_model,
        op: Operation::ModelGenerate,
        input_hash: input.raw_input_hash.clone(),
        input_tokens,
        max_tokens: input.max_tokens,
        idempotency_scope: route_scope,
        failover_from,
        pending_hits: pending_hits.as_ref(),
    };
    let max_tokens = input.max_tokens;
    let check = |m: &crate::config::ModelConfig, shape: capabilities::Shape| {
        shape.check_tools(
            &input.messages,
            &input.tools,
            input.tool_choice.as_ref(),
            input.parallel_tool_calls,
            input.has_tool_history,
        )?;
        capabilities::checks::check_response_format(shape, input.response_format.as_ref())?;
        capabilities::checks::check_sampling(shape, &input.sampling, input.provider_options.as_ref())?;
        capabilities::check_generate(m, shape, input.provider_options.as_ref(), max_tokens)
    };
    let admit_res = match idem_key {
        Some(k) => paid::admit_with_key(state, &ask, k, spec, check).await,
        None => paid::admit_with_optional_key(state, &ask, headers, spec, check).await,
    };
    let (paid, admitted) = match admit_res {
        Ok(v) => v,
        Err(e) => {
            // Capability mismatches fail before any reservation or upstream dispatch; on a route
            // alias, fall through to the next authorized target that supports the request.
            let retryable = matches!(e.code, Code::Unavailable | Code::Overloaded)
                || (route_scope.is_some() && e.code == Code::UnsupportedCapability);
            let err = requests::refused(&state.kernel.db, &state.metrics, &ask, e).await;
            return if retryable {
                TargetAttempt::Retry {
                    err,
                    released_req_id: None,
                }
            } else {
                TargetAttempt::Fatal(err)
            };
        }
    };
    let ticket = match paid.ticket(state, ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return TargetAttempt::Duplicate(*duplicate),
    };
    // Hits were committed atomically in the reservation tx above; clear them before spawning so a
    // post-ticket no-charge retry onto a fallback target does not record them twice.
    *pending_hits = None;
    let req_id = ticket.request_id;
    let mut messages = input.messages.clone();
    if let Some(guard) = &input.chain_guard {
        guard.strip_foreign_signatures(target_model, &mut messages);
    }
    let cache = input.cache_for(&admitted.config);
    let (_, mut rx, abort) = generate::spawn_model_stream(
        state,
        generate::StreamLaunch {
            ticket,
            config: &admitted.config,
            fallback_model: target_model,
            system: input.system.clone(),
            messages,
            max_tokens: input.max_tokens,
            provider_options: input.provider_options.clone(),
            tool_params: crate::model::tools::ToolParams {
                tools: input.tools.clone(),
                tool_choice: input.tool_choice.clone(),
                parallel_tool_calls: input.parallel_tool_calls,
                response_format: input.response_format.clone(),
                cache,
                sampling: input.sampling.clone(),
            },
            start: json!({}),
            buffer: if input.stream { generate::BUFFER } else { 64 },
            pre_dispatch_cancel: None,
            chain_guard: input.chain_guard.clone(),
            probe_guard,
        },
    );

    let mut pending = VecDeque::new();
    while let Some(msg) = rx.recv().await {
        match msg {
            StreamMsg::Start(_) => {}
            StreamMsg::Usage { .. } => pending.push_back(msg),
            // One per tool index says it all, so repeats never grow the queue.
            StreamMsg::InvalidSignature(i) => {
                let held = |m: &StreamMsg| matches!(m, StreamMsg::InvalidSignature(j) if *j == i);
                if !pending.iter().any(held) {
                    pending.push_back(msg);
                }
            }
            StreamMsg::Delta(_)
            | StreamMsg::ToolCallDelta(_)
            | StreamMsg::Drain(_)
            | StreamMsg::Done { .. } => {
                pending.push_back(msg);
                return TargetAttempt::Ready {
                    rx,
                    pending,
                    req_id,
                    abort,
                };
            }
            StreamMsg::Error { code, no_charge } => {
                let err = error_from_stream_code(code);
                return if no_charge && matches!(code, "upstream_failed" | "overloaded" | "unavailable") {
                    TargetAttempt::Retry {
                        err,
                        released_req_id: Some(req_id),
                    }
                } else {
                    TargetAttempt::Fatal(err)
                };
            }
        }
    }
    TargetAttempt::Fatal(ApiError::new(Code::UpstreamFailed))
}

struct DispatchRun<'a> {
    state: &'a State,
    ctx: &'a RequestCtx,
    key: &'a ApiKeyAuth,
    headers: &'a HeaderMap,
    input: &'a GatewayDispatchInput,
    route_scope: Option<&'a str>,
    route_id: Option<&'a str>,
    idem_key: Option<&'a IdemKey>,
    estimated_input_tokens: i64,
    output_policies: &'a Arc<[PolicySpec]>,
}

struct AttemptCursor {
    last_err: Option<ApiError>,
    failover_from: Option<Uuid>,
    attempted: bool,
}

impl AttemptCursor {
    fn next_ctx(&mut self, ctx: &RequestCtx) -> (RequestCtx, Option<Uuid>) {
        if !self.attempted {
            self.attempted = true;
            return (ctx.clone(), None);
        }
        let attempt_ctx = RequestCtx {
            id: Uuid::now_v7(),
            origin: ctx.origin.clone(),
            preview_label: ctx.preview_label.clone(),
            client_ip: ctx.client_ip,
            trace: ctx.trace.clone(),
        };
        (attempt_ctx, Some(ctx.id))
    }
}

async fn run_candidate_attempt(
    run: &DispatchRun<'_>,
    cursor: &mut AttemptCursor,
    pending_hits: &mut Option<PendingInputHits>,
    target_model: &str,
    probe_guard: Option<routing::health::HalfOpenProbeGuard>,
) -> Option<DispatchResult> {
    let (attempt_ctx, parent_request_id) = cursor.next_ctx(run.ctx);
    match try_target(
        run.state,
        &attempt_ctx,
        run.key,
        run.headers,
        run.input,
        Target {
            model: target_model,
            route_scope: run.route_scope,
            route_id: run.route_id,
            parent_request_id,
            failover_from: cursor.failover_from,
            idem_key: run.idem_key,
            input_tokens: run.estimated_input_tokens,
            probe_guard,
        },
        pending_hits,
    )
    .await
    {
        TargetAttempt::Ready {
            rx,
            pending,
            req_id,
            abort,
        } => Some(DispatchResult::Ready {
            rx,
            pending,
            req_id,
            target_model: target_model.to_owned(),
            route_id: run.route_id.map(str::to_owned),
            output_policies: Arc::clone(run.output_policies),
            estimated_input_tokens: run.estimated_input_tokens,
            abort,
        }),
        TargetAttempt::Duplicate(resp) => Some(DispatchResult::Duplicate(resp)),
        TargetAttempt::Fatal(e) => Some(DispatchResult::Refused(e)),
        TargetAttempt::Retry { err, released_req_id } => {
            if let Some(id) = released_req_id {
                cursor.failover_from = Some(id);
            }
            cursor.last_err = Some(err);
            None
        }
    }
}

/// Resolve route candidates, check idempotent replays, run input guardrails, re-check the size
/// cap after redaction, load output policies, and dispatch with failover across authorized targets.
pub(crate) async fn execute(
    state: &State,
    ctx: &RequestCtx,
    key: &ApiKeyAuth,
    headers: &HeaderMap,
    input: &mut GatewayDispatchInput,
) -> DispatchResult {
    // Resolve and authorize candidate targets BEFORE evaluating input guardrails so an
    // unauthorized caller cannot probe policies or accumulate hits or lockouts against an app;
    // admission still re-authorizes inside its reservation transaction.
    let plan = match routing::runtime::resolve_authorized_candidates(
        &state.kernel.db,
        &key.app_id,
        key.principal.id,
        &input.model,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return DispatchResult::Refused(e),
    };
    let targets = routing::runtime::order_targets(
        plan.strategy,
        &plan.targets,
        &state.target_health,
        std::time::Instant::now(),
    );
    if targets.is_empty() {
        let ask = Ask {
            route_id: plan.route_id.as_deref(),
            ..Ask::for_api_key(ctx, key, &input.model, Operation::ModelGenerate)
        };
        return DispatchResult::Refused(
            requests::refused(
                &state.kernel.db,
                &state.metrics,
                &ask,
                ApiError::new(Code::Forbidden),
            )
            .await,
        );
    }

    let ask = Ask {
        route_id: plan.route_id.as_deref(),
        ..Ask::for_api_key(ctx, key, &targets[0], Operation::ModelGenerate)
    };
    let refuse = |e: ApiError| requests::refused(&state.kernel.db, &state.metrics, &ask, e);
    let route_scope = plan.route_id.as_deref().map(|r| format!("route:{r}"));
    let (dup_scope, dup_rev) = match route_scope.as_deref() {
        Some(scope) => (scope, 0),
        None => (targets[0].as_str(), plan.primary_revision.unwrap_or(0)),
    };
    let idem_key = if headers.contains_key("idempotency-key") {
        match paid::key(state, headers) {
            Ok(k) => Some(k),
            Err(e) => return DispatchResult::Refused(refuse(e).await),
        }
    } else {
        None
    };
    let expected_hash = idem_key.as_ref().map(|k| {
        crate::accounting::request_hash(
            k,
            Operation::ModelGenerate.as_str(),
            &input.raw_input_hash,
            dup_scope,
            dup_rev,
        )
    });
    if let (Some(k), Some(eh)) = (&idem_key, expected_hash.as_deref()) {
        match check_duplicate_admitted(&state.kernel.db, &state.metrics, &ask, k, eh).await {
            Ok(Some(dup)) => return DispatchResult::Duplicate(dup),
            Ok(None) => {}
            Err(e) => return DispatchResult::Refused(refuse(e).await),
        }
    }

    let unredacted_system = (!input.cache.system.is_empty())
        .then(|| input.system.clone())
        .flatten();
    let pending = match prepare_or_recheck_parts(
        &state.kernel.db,
        &state.metrics,
        &state.guardrail_cache,
        &ask,
        idem_key.as_ref().zip(expected_hash.as_deref()),
        GuardInput {
            system: &mut input.system,
            system_segments: &mut input.system_segments,
            messages: &mut input.messages,
            tools: &mut input.tools,
            response_format: input.response_format.as_mut(),
        },
    )
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(dup)) => return DispatchResult::Duplicate(dup),
        Err(e) => return DispatchResult::Refused(refuse(e).await),
    };

    if !input.system_segments.is_empty() {
        input.system = Some(input.system_segments.join("\n\n"));
    }
    if let (Some(before), Some(after)) = (&unredacted_system, &input.system) {
        input.cache.system = keep_system_marks(before, after, &input.cache.system);
    }
    let max_chars = state.kernel.config.limits.model_max_input_chars;
    match input.total_chars(max_chars) {
        Ok(chars) if chars <= max_chars => {}
        Ok(_) => {
            let err = ApiError::validation(format!(
                "Keep message and schema text within {max_chars} characters total."
            ))
            .field("messages");
            return DispatchResult::Refused(refuse(err).await);
        }
        Err(e) => return DispatchResult::Refused(refuse(e).await),
    }
    // Estimate once after redaction; every failover target reserves against the same count.
    let estimated_input_tokens = chat_input_tokens(
        input.system.as_deref(),
        &input.messages,
        &input.tools,
        input.tool_choice.as_ref(),
        input.response_format.as_ref(),
    );

    let output_policies = Arc::clone(&pending.output_policies);
    let mut pending_hits = Some(pending);
    let run = DispatchRun {
        state,
        ctx,
        key,
        headers,
        input,
        route_scope: route_scope.as_deref(),
        route_id: plan.route_id.as_deref(),
        idem_key: idem_key.as_ref(),
        estimated_input_tokens,
        output_policies: &output_policies,
    };
    let mut cursor = AttemptCursor {
        last_err: None,
        failover_from: None,
        attempted: false,
    };
    let mut deferred_busy: Vec<String> = Vec::new();
    for target_model in &targets {
        let probe_guard = match state
            .target_health
            .try_claim_probe(target_model, std::time::Instant::now())
        {
            routing::health::ProbeClaim::NotNeeded => None,
            routing::health::ProbeClaim::Claimed(g) => Some(g),
            routing::health::ProbeClaim::Busy => {
                deferred_busy.push(target_model.clone());
                continue;
            }
        };
        if let Some(done) =
            run_candidate_attempt(&run, &mut cursor, &mut pending_hits, target_model, probe_guard).await
        {
            return done;
        }
    }
    // Last resort for routes where every candidate was actively probing (for example single-target routes).
    for target_model in &deferred_busy {
        if let Some(done) =
            run_candidate_attempt(&run, &mut cursor, &mut pending_hits, target_model, None).await
        {
            return done;
        }
    }
    DispatchResult::Refused(
        cursor
            .last_err
            .unwrap_or_else(|| ApiError::new(Code::UpstreamFailed)),
    )
}

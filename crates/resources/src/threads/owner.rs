//! Tracked background lifecycle owner for thread turns: acquires the turn lease, releases the
//! paid ticket (and any lease) without charge if the client drops before dispatch, drains the
//! output-guarded stream to completion, persists storage-redacted turns, and clears the lease.

use std::{collections::VecDeque, convert::Infallible, sync::Arc, time::Duration};

use axum::response::sse::Event;
use futures::StreamExt;
use kernel::{ApiError, Code};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use super::store::{PersistArgs, acquire_turn_lease, commit_turn, release_turn_lease};
use crate::{
    capabilities::ProviderOptions,
    config::ResourceConfig,
    generate::{BUFFER, StreamLaunch, spawn_model_stream},
    guardrails::{
        engine::{MAX_EVAL_BYTES, PolicySpec},
        output::{GuardedEvent, OutputGuardCtx, guard_stream},
    },
    model::{Message, StreamAbort, StreamMsg, tools::ToolParams},
    paid::{self, Ticket},
    process_metrics::ProcessMetrics,
    sse::{event as sse_event, guarded_to_sse},
    state::{State, db_kind},
    telemetry::record::SpanScope,
};

pub(crate) struct TurnDispatch {
    pub state: State,
    pub ticket: Ticket,
    pub config: ResourceConfig,
    pub release: Option<String>,
    pub thread_id: Uuid,
    pub app_id: String,
    pub principal_id: Uuid,
    pub resource_id: String,
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    pub provider_options: Option<ProviderOptions>,
    pub effective_parent_id: Option<Uuid>,
    pub explicit_parent: bool,
    pub redacted_user_content: String,
    pub policies: Arc<[PolicySpec]>,
    pub turn_start_unix_nano: u128,
}

struct TurnStreamOwner {
    db: PgPool,
    metrics: Arc<ProcessMetrics>,
    telemetry: Arc<crate::telemetry::Telemetry>,
    trace: kernel::trace_context::TraceContext,
    turn_start_unix_nano: u128,
    thread_id: Uuid,
    app_id: String,
    principal_id: Uuid,
    request_id: Uuid,
    resource_id: String,
    parent_id: Option<Uuid>,
    expected_generation: i64,
    redacted_user_content: String,
    policies: Arc<[PolicySpec]>,
    stall: Duration,
}

pub(crate) type TurnSseReady = (mpsc::Receiver<Result<Event, Infallible>>, DropGuard);

async fn send_sse(
    tx: &mut Option<mpsc::Sender<Result<Event, Infallible>>>,
    stall: Duration,
    ev: Event,
    pre_dispatch_cancel: &CancellationToken,
) {
    let Some(sender) = tx.as_ref() else {
        return;
    };
    if tokio::time::timeout(stall, sender.send(Ok(ev)))
        .await
        .map_or(true, |r| r.is_err())
    {
        pre_dispatch_cancel.cancel();
        *tx = None;
    }
}

/// Runs inside `state.tracker` immediately after paid admission: acquires the thread lease,
/// releases the ticket (and any lease) without charge if lease acquisition fails or the HTTP
/// handler dropped before streaming began, and otherwise dispatches and persists the turn.
pub(crate) async fn own_turn_lifecycle(
    d: TurnDispatch,
    ready_tx: oneshot::Sender<Result<TurnSseReady, ApiError>>,
) {
    let db = d.state.kernel.db.clone();
    let request_id = d.ticket.request_id;
    let turn_state = d.state.clone();
    let turn_trace = d.ticket.trace.clone();
    let turn_app = d.app_id.clone();
    let turn_res = d.resource_id.clone();
    let turn_thread = d.thread_id;
    let turn_start = d.turn_start_unix_nano;
    let expected_generation = match acquire_turn_lease(
        &d.state,
        d.thread_id,
        &d.app_id,
        d.principal_id,
        request_id,
        d.effective_parent_id,
        d.explicit_parent,
    )
    .await
    {
        Ok(consent_gen) => consent_gen,
        Err(e) => {
            let released = paid::release(&d.state, request_id, e.code, e.code.as_str()).await;
            let error = if released.confirmed {
                e
            } else {
                ApiError::new(released.code).request(request_id)
            };
            let _ = ready_tx.send(Err(error));
            turn_state.telemetry.record_thread_turn(
                SpanScope {
                    trace: &turn_trace,
                    app_id: &turn_app,
                    resource_id: &turn_res,
                    request_id,
                    start_unix_nano: turn_start,
                },
                turn_thread,
                Some(released.outcome),
            );
            return;
        }
    };

    if ready_tx.is_closed() {
        let released = paid::release(&d.state, request_id, Code::Unavailable, "client_disconnect").await;
        release_turn_lease(&db, d.thread_id, request_id).await;
        turn_state.telemetry.record_thread_turn(
            SpanScope {
                trace: &turn_trace,
                app_id: &turn_app,
                resource_id: &turn_res,
                request_id,
                start_unix_nano: turn_start,
            },
            turn_thread,
            Some(released.outcome),
        );
        return;
    }

    let pre_dispatch_cancel = CancellationToken::new();
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(BUFFER);
    if ready_tx
        .send(Ok((sse_rx, pre_dispatch_cancel.clone().drop_guard())))
        .is_err()
    {
        let released = paid::release(&d.state, request_id, Code::Unavailable, "client_disconnect").await;
        release_turn_lease(&db, d.thread_id, request_id).await;
        turn_state.telemetry.record_thread_turn(
            SpanScope {
                trace: &turn_trace,
                app_id: &turn_app,
                resource_id: &turn_res,
                request_id,
                start_unix_nano: turn_start,
            },
            turn_thread,
            Some(released.outcome),
        );
        return;
    }

    let model = crate::generate::upstream_model_name(&d.config, "");
    let start = json!({
        "request_id": request_id,
        "thread_id": d.thread_id,
        "model": model,
        "release": d.release,
        "resource_revision": d.ticket.revision,
    });
    let (_, rx, abort) = spawn_model_stream(
        &d.state,
        StreamLaunch {
            ticket: d.ticket,
            config: &d.config,
            fallback_model: "",
            system: d.system_prompt,
            messages: d.messages,
            max_tokens: d.max_tokens,
            provider_options: d.provider_options,
            tool_params: ToolParams::default(),
            start,
            buffer: BUFFER,
            pre_dispatch_cancel: Some(pre_dispatch_cancel.clone()),
            chain_guard: None,
            probe_guard: None,
        },
    );

    let owner = TurnStreamOwner {
        db,
        metrics: d.state.metrics.clone(),
        telemetry: turn_state.telemetry.clone(),
        trace: turn_trace,
        turn_start_unix_nano: turn_start,
        thread_id: d.thread_id,
        app_id: d.app_id,
        principal_id: d.principal_id,
        request_id,
        resource_id: d.resource_id,
        parent_id: d.effective_parent_id,
        expected_generation,
        redacted_user_content: d.redacted_user_content,
        policies: d.policies,
        stall: d.state.stall,
    };
    run_turn_owner(owner, rx, abort, Some(sse_tx), pre_dispatch_cancel).await;
}

/// Consumes `guard_stream` to completion regardless of HTTP client disconnect, propagates
/// client disconnect (via the HTTP stream's `DropGuard` or SSE stall/close) before provider
/// dispatch into `pre_dispatch_cancel` so queued turns release without charge, persists the
/// redacted turn on clean `Done`, and always clears `active_turn_id`.
async fn run_turn_owner(
    owner: TurnStreamOwner,
    rx: mpsc::Receiver<StreamMsg>,
    abort: StreamAbort,
    mut sse_tx: Option<mpsc::Sender<Result<Event, Infallible>>>,
    pre_dispatch_cancel: CancellationToken,
) {
    let mut stream = Box::pin(guard_stream(
        rx,
        VecDeque::new(),
        OutputGuardCtx {
            db: owner.db.clone(),
            metrics: owner.metrics.clone(),
            request_id: owner.request_id,
            app_id: owner.app_id.clone(),
            principal_id: owner.principal_id,
            api_key_id: None,
            policies: owner.policies,
            response_format: None,
            abort: Some(abort),
        },
    ));
    let mut assistant = String::new();
    let mut assistant_overflow = false;
    let mut input_tokens: Option<i64> = None;
    let mut output_tokens: Option<i64> = None;
    let mut lease_released = false;
    let mut turn_error: Option<&'static str> = Some("stream_ended");

    while let Some(ev) = stream.next().await {
        match ev {
            GuardedEvent::Start(v) => {
                if let Some(sse) = guarded_to_sse(GuardedEvent::Start(v)) {
                    send_sse(&mut sse_tx, owner.stall, sse, &pre_dispatch_cancel).await;
                }
            }
            GuardedEvent::Delta(text) => {
                if assistant.len().saturating_add(text.len()) > MAX_EVAL_BYTES {
                    assistant_overflow = true;
                } else {
                    assistant.push_str(&text);
                }
                if let Some(sse) = guarded_to_sse(GuardedEvent::Delta(text)) {
                    send_sse(&mut sse_tx, owner.stall, sse, &pre_dispatch_cancel).await;
                }
            }
            GuardedEvent::ToolCallDelta(_) | GuardedEvent::InvalidSignature(_) => {}
            GuardedEvent::Usage {
                usage_json,
                input_tokens: i,
                output_tokens: o,
                breakdown,
            } => {
                input_tokens = i;
                output_tokens = o;
                if let Some(sse) = guarded_to_sse(GuardedEvent::Usage {
                    usage_json,
                    input_tokens: i,
                    output_tokens: o,
                    breakdown,
                }) {
                    send_sse(&mut sse_tx, owner.stall, sse, &pre_dispatch_cancel).await;
                }
            }
            GuardedEvent::Done {
                finish_reason,
                native,
            } => {
                let persisted = if assistant_overflow {
                    release_turn_lease(&owner.db, owner.thread_id, owner.request_id).await;
                    lease_released = true;
                    None
                } else {
                    match commit_turn(
                        &owner.db,
                        PersistArgs {
                            thread_id: owner.thread_id,
                            app_id: owner.app_id.clone(),
                            principal_id: owner.principal_id,
                            request_id: owner.request_id,
                            resource_id: owner.resource_id.clone(),
                            parent_id: owner.parent_id,
                            expected_generation: owner.expected_generation,
                            user_content: owner.redacted_user_content.clone(),
                            assistant_content: std::mem::take(&mut assistant),
                            finish_reason,
                            input_tokens,
                            output_tokens,
                        },
                    )
                    .await
                    {
                        Ok(ids) => {
                            lease_released = true;
                            ids
                        }
                        Err(e) => {
                            tracing::error!(
                                thread_id = %owner.thread_id,
                                request_id = %owner.request_id,
                                kind = %db_kind(&e),
                                "failed to persist conversation turn"
                            );
                            release_turn_lease(&owner.db, owner.thread_id, owner.request_id).await;
                            lease_released = true;
                            None
                        }
                    }
                };
                turn_error = if persisted.is_some() {
                    None
                } else if assistant_overflow {
                    Some("assistant_overflow")
                } else {
                    Some("turn_persist_failed")
                };
                let mut done = json!({
                    "thread_id": owner.thread_id,
                    "persisted": persisted.is_some(),
                });
                if let Some((uid, aid)) = persisted {
                    done["user_message_id"] = json!(uid);
                    done["assistant_message_id"] = json!(aid);
                }
                if let Some(r) = finish_reason {
                    done["finish_reason"] = json!(r);
                }
                if let Some(n) = native {
                    done["native"] = n;
                }
                send_sse(
                    &mut sse_tx,
                    owner.stall,
                    sse_event("done", done),
                    &pre_dispatch_cancel,
                )
                .await;
            }
            other => {
                release_turn_lease(&owner.db, owner.thread_id, owner.request_id).await;
                lease_released = true;
                turn_error = Some(match &other {
                    GuardedEvent::StreamError(code) => *code,
                    GuardedEvent::Blocked(_) => "content_filter",
                    GuardedEvent::BufferLimitExceeded => "buffer_limit_exceeded",
                    GuardedEvent::GuardrailError => "guardrail_error",
                    _ => "stream_error",
                });
                if let Some(sse) = guarded_to_sse(other) {
                    send_sse(&mut sse_tx, owner.stall, sse, &pre_dispatch_cancel).await;
                }
            }
        }
    }

    if !lease_released {
        release_turn_lease(&owner.db, owner.thread_id, owner.request_id).await;
    }
    owner.telemetry.record_thread_turn(
        SpanScope {
            trace: &owner.trace,
            app_id: &owner.app_id,
            resource_id: &owner.resource_id,
            request_id: owner.request_id,
            start_unix_nano: owner.turn_start_unix_nano,
        },
        owner.thread_id,
        turn_error,
    );
}

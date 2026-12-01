//! Storage consent planning, bounded `previous_response_id` chain traversal, and
//! normalized turn assembly for `/v1/responses`.

use std::ops::Range;

use kernel::{ApiError, ApiResult, Code, config::Limits};
use serde_json::Value;
use uuid::Uuid;

use super::parse::{NormalizedItem, ParsedRequest, bad, item_to_json, parse_stored_items};
use crate::{
    accounting::chat_input_tokens,
    model::{Message, ResponseFormat, Role, tools::MAX_TOOLS},
    openai_gateway::tools::ToolPairingValidator,
    state::State,
    threads::guard::threads_disabled_error,
};

pub(crate) const MAX_CHAIN_DEPTH: i32 = 64;

#[derive(Debug, Clone)]
pub(crate) struct StoredTurn {
    pub resource_id: String,
    pub input_items: Vec<NormalizedItem>,
    pub output_items: Vec<NormalizedItem>,
}

pub(crate) struct StoragePlan {
    pub should_store: bool,
    pub threads_generation: i64,
    pub previous_response_id: Option<Uuid>,
    pub chain_depth: i32,
    pub ancestor_ids: Vec<Uuid>,
    pub ancestors: Vec<StoredTurn>,
}

#[derive(Debug, Clone)]
pub(crate) enum TurnItemRef {
    System { role: String, seg_idx: usize },
    Message { msg_idx: usize, role: String },
    FunctionCall { msg_idx: usize, tc_idx: usize },
    FunctionCallOutput { msg_idx: usize },
}

pub(crate) struct AssembledTurn {
    pub model: String,
    pub prompt_usr_text: Option<String>,
    pub system_segments: Vec<String>,
    pub instructions_seg_idx: Option<usize>,
    pub raw_system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<crate::model::ToolDefinition>,
    pub tool_choice: Option<crate::model::ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub provider_options: Option<crate::capabilities::ProviderOptions>,
    pub response_format: Option<ResponseFormat>,
    pub max_output_tokens: u32,
    pub stream: bool,
    pub reasoning: Option<Value>,
    pub metadata: serde_json::Map<String, Value>,
    pub turn_item_refs: Vec<TurnItemRef>,
    pub signature_origins: Vec<(Range<usize>, String)>,
    pub raw_input_items: Value,
    pub estimated_input_tokens: i64,
    pub has_tool_history: bool,
}

#[derive(sqlx::FromRow)]
struct ChainRow {
    id: Uuid,
    resource_id: String,
    chain_depth: i32,
    input_items: Value,
    output_items: Value,
    is_cycle: bool,
}

pub(crate) async fn prepare_storage(
    state: &State,
    app_id: &str,
    principal_id: Uuid,
    store: Option<bool>,
    previous_response_id: Option<Uuid>,
) -> ApiResult<StoragePlan> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, principal_id, app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    let row: Option<(bool, bool, i64)> =
        sqlx::query_as("SELECT enabled, store_threads, threads_generation FROM apps WHERE id = $1")
            .bind(app_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((true, store_threads, threads_generation)) = row else {
        return Err(ApiError::new(Code::Forbidden));
    };
    if previous_response_id.is_some() && !store_threads {
        return Err(threads_disabled_error());
    }
    let should_store = match store {
        Some(false) => false,
        None => store_threads,
        Some(true) if store_threads => true,
        Some(true) => return Err(threads_disabled_error()),
    };
    let Some(prev_id) = previous_response_id else {
        return Ok(StoragePlan {
            should_store,
            threads_generation,
            previous_response_id: None,
            chain_depth: 1,
            ancestor_ids: Vec::new(),
            ancestors: Vec::new(),
        });
    };

    let rows: Vec<ChainRow> = sqlx::query_as(
        "WITH RECURSIVE chain AS (
            SELECT id, resource_id, previous_response_id, chain_depth, input_items, output_items,
                   1 AS hop, ARRAY[id] AS visited, false AS is_cycle
              FROM responses
             WHERE id = $1 AND app_id = $2 AND principal_id = $3 AND threads_generation = $4
            UNION ALL
            SELECT r.id, r.resource_id, r.previous_response_id, r.chain_depth, r.input_items, r.output_items,
                   c.hop + 1, c.visited || r.id, (r.id = ANY(c.visited))
              FROM responses r JOIN chain c ON r.id = c.previous_response_id
             WHERE r.app_id = $2 AND r.principal_id = $3 AND r.threads_generation = $4
               AND NOT c.is_cycle AND c.hop <= 64
        )
        SELECT id, resource_id, chain_depth, input_items, output_items, is_cycle FROM chain ORDER BY hop DESC",
    )
    .bind(prev_id)
    .bind(app_id)
    .bind(principal_id)
    .bind(threads_generation)
    .fetch_all(&mut *conn)
    .await?;

    if rows.is_empty() {
        return Err(ApiError::with_message(
            Code::NotFound,
            "Previous response not found.",
        ));
    }
    if rows.iter().any(|r| r.is_cycle) {
        return Err(
            ApiError::with_message(Code::Conflict, "Cycle detected in response chain.")
                .field("previous_response_id"),
        );
    }
    let parent_depth = rows.last().map_or(0, |r| r.chain_depth);
    if parent_depth >= MAX_CHAIN_DEPTH || rows.len() as i32 >= MAX_CHAIN_DEPTH {
        return Err(bad(
            "Response chain depth cannot exceed 64.",
            "previous_response_id",
        ));
    }
    let mut ancestor_ids = Vec::with_capacity(rows.len());
    let mut ancestors = Vec::with_capacity(rows.len());
    for row in rows {
        ancestor_ids.push(row.id);
        ancestors.push(StoredTurn {
            resource_id: row.resource_id,
            input_items: parse_stored_items(&row.input_items)?,
            output_items: parse_stored_items(&row.output_items)?,
        });
    }
    Ok(StoragePlan {
        should_store,
        threads_generation,
        previous_response_id: Some(prev_id),
        chain_depth: parent_depth + 1,
        ancestor_ids,
        ancestors,
    })
}

fn flush_assistant(
    pending: &mut Option<Message>,
    messages: &mut Vec<Message>,
    pairing: &mut ToolPairingValidator,
) -> ApiResult<()> {
    if let Some(msg) = pending.take() {
        pairing.on_assistant(&msg.tool_calls)?;
        messages.push(msg);
    }
    Ok(())
}

fn push_stored_output(
    items: &[NormalizedItem],
    messages: &mut Vec<Message>,
    pairing: &mut ToolPairingValidator,
) -> ApiResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    // Streaming can interleave text and function calls within one assistant turn.
    let mut message = Message::text(Role::Assistant, String::new());
    for item in items {
        match item {
            NormalizedItem::Message { role, text } if role == "assistant" => {
                message.content.push_str(text);
            }
            NormalizedItem::FunctionCall(call) => message.tool_calls.push(call.clone()),
            _ => return Err(ApiError::internal("stored response output had an invalid item")),
        }
    }
    if message.tool_calls.len() > MAX_TOOLS {
        return Err(bad("Too many function calls in one assistant turn.", "input"));
    }
    pairing.on_assistant(&message.tool_calls)?;
    messages.push(message);
    Ok(())
}

fn push_items(
    items: &[NormalizedItem],
    sys_parts: &mut Vec<String>,
    pending: &mut Option<Message>,
    messages: &mut Vec<Message>,
    pairing: &mut ToolPairingValidator,
    record_refs: bool,
) -> ApiResult<Vec<TurnItemRef>> {
    let mut refs = Vec::new();
    for item in items {
        match item {
            NormalizedItem::Message { role, text } => match role.as_str() {
                "system" | "developer" => {
                    flush_assistant(pending, messages, pairing)?;
                    pairing.on_non_tool_turn()?;
                    let seg_idx = sys_parts.len();
                    sys_parts.push(text.clone());
                    if record_refs {
                        refs.push(TurnItemRef::System {
                            role: role.clone(),
                            seg_idx,
                        });
                    }
                }
                "user" => {
                    flush_assistant(pending, messages, pairing)?;
                    pairing.on_non_tool_turn()?;
                    if record_refs {
                        refs.push(TurnItemRef::Message {
                            msg_idx: messages.len(),
                            role: "user".into(),
                        });
                    }
                    messages.push(Message::text(Role::User, text.clone()));
                }
                "assistant" => {
                    flush_assistant(pending, messages, pairing)?;
                    if record_refs {
                        refs.push(TurnItemRef::Message {
                            msg_idx: messages.len(),
                            role: "assistant".into(),
                        });
                    }
                    *pending = Some(Message::text(Role::Assistant, text.clone()));
                }
                _ => return Err(bad("Unsupported message role.", "input")),
            },
            NormalizedItem::FunctionCall(tc) => {
                let msg_idx = messages.len();
                let slot = pending.get_or_insert_with(|| Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    tool_name: None,
                });
                if slot.tool_calls.len() >= MAX_TOOLS {
                    return Err(bad("Too many function calls in one assistant turn.", "input"));
                }
                let tc_idx = slot.tool_calls.len();
                slot.tool_calls.push(tc.clone());
                if record_refs {
                    refs.push(TurnItemRef::FunctionCall { msg_idx, tc_idx });
                }
            }
            NormalizedItem::FunctionCallOutput { call_id, output } => {
                flush_assistant(pending, messages, pairing)?;
                let canonical = pairing.on_tool(call_id, None)?;
                if record_refs {
                    refs.push(TurnItemRef::FunctionCallOutput {
                        msg_idx: messages.len(),
                    });
                }
                messages.push(Message {
                    role: Role::Tool,
                    content: output.clone(),
                    tool_calls: Vec::new(),
                    tool_call_id: Some(call_id.clone()),
                    tool_name: Some(canonical),
                });
            }
        }
    }
    Ok(refs)
}

pub(super) fn assemble_turn(
    limits: &Limits,
    parsed: ParsedRequest,
    ancestors: &[StoredTurn],
) -> ApiResult<AssembledTurn> {
    let mut sys_parts: Vec<String> = Vec::new();
    if let Some(p) = parsed.prompt_sys {
        sys_parts.push(p);
    }
    let instructions_seg_idx = parsed.instructions.map(|i| {
        let idx = sys_parts.len();
        sys_parts.push(i);
        idx
    });

    let (mut messages, mut pairing, mut pending) = (Vec::new(), ToolPairingValidator::default(), None);
    let mut signature_origins = Vec::with_capacity(ancestors.len());
    for turn in ancestors {
        let start = messages.len();
        let _ = push_items(
            &turn.input_items,
            &mut sys_parts,
            &mut pending,
            &mut messages,
            &mut pairing,
            false,
        )?;
        flush_assistant(&mut pending, &mut messages, &mut pairing)?;
        push_stored_output(&turn.output_items, &mut messages, &mut pairing)?;
        signature_origins.push((start..messages.len(), turn.resource_id.clone()));
    }

    let raw_input_items = Value::Array(parsed.input_items.iter().map(item_to_json).collect());
    let prompt_usr_text = parsed.prompt_usr.clone();
    let mut current_items =
        Vec::with_capacity(parsed.input_items.len() + usize::from(parsed.prompt_usr.is_some()));
    if let Some(usr) = parsed.prompt_usr {
        current_items.push(NormalizedItem::Message {
            role: "user".into(),
            text: usr,
        });
    }
    current_items.extend(parsed.input_items);
    if current_items.is_empty() {
        return Err(bad(
            "input is required and must contain at least one item.",
            "input",
        ));
    }

    let current_start = if prompt_usr_text.is_some() { 1 } else { 0 };
    let mut turn_item_refs = push_items(
        &current_items,
        &mut sys_parts,
        &mut pending,
        &mut messages,
        &mut pairing,
        true,
    )?;
    if current_start == 1 && !turn_item_refs.is_empty() {
        // Keep managed `prompt_usr` private to provider execution; never materialize into stored/echoed input_items.
        turn_item_refs.remove(0);
    }
    flush_assistant(&mut pending, &mut messages, &mut pairing)?;
    pairing.finish()?;

    if messages.is_empty() || messages.len() > limits.model_max_items {
        return Err(bad(
            format!("Send 1 to {} non-system messages.", limits.model_max_items),
            "input",
        ));
    }
    let raw_system = (!sys_parts.is_empty()).then(|| sys_parts.join("\n\n"));
    let total_chars: usize = messages.iter().map(Message::char_count).sum::<usize>()
        + raw_system.as_ref().map_or(0, |s| s.chars().count())
        + parsed.tool_chars
        + parsed.format_chars;
    if total_chars > limits.model_max_input_chars {
        return Err(bad(
            format!(
                "Keep input and schema text within {} characters total.",
                limits.model_max_input_chars
            ),
            "input",
        ));
    }

    let estimated_input_tokens = chat_input_tokens(
        raw_system.as_deref(),
        &messages,
        &parsed.tools,
        parsed.tool_choice.as_ref(),
        parsed.response_format.as_ref(),
    );
    let has_tool_history = Message::has_tool_history(&messages);

    Ok(AssembledTurn {
        model: parsed.model,
        prompt_usr_text,
        system_segments: sys_parts,
        instructions_seg_idx,
        raw_system,
        messages,
        tools: parsed.tools,
        tool_choice: parsed.tool_choice,
        parallel_tool_calls: parsed.parallel_tool_calls,
        provider_options: parsed.provider_options,
        response_format: parsed.response_format,
        max_output_tokens: parsed.max_output_tokens,
        stream: parsed.stream,
        reasoning: parsed.reasoning,
        metadata: parsed.metadata,
        turn_item_refs,
        signature_origins,
        raw_input_items,
        estimated_input_tokens,
        has_tool_history,
    })
}

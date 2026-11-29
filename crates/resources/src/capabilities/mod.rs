//! The capability matrix of a model resource: which request options each operation accepts,
//! derived from the connection's protocol and preset and from the resource configuration (the
//! model's own capability flags). Admission refuses any option outside it with
//! `422 unsupported_option` naming the field; nothing is dropped. Shown to operators at
//! `GET /api/v1/admin/resources/{id}/capabilities` and to apps, per granted operation, in
//! `GET /_mw/api/v1/app`. Contract: docs/CAPABILITIES.md.

pub mod checks;
pub mod provider_options;

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    authz::Operation,
    config::Limits,
    context::{Operator, RequestCtx},
};
use serde_json::{Map, Value, json};

use crate::{
    body::escape,
    config::{ModelConfig, ProviderKind, ResourceConfig, load_revision},
    connection::{self, Preset, Protocol},
    state::State,
};
pub use provider_options::ProviderOptions;
use provider_options::{MAX_GEMINI_BUDGET, MIN_THINKING_BUDGET, Thinking};

/// How a model resource is reached, as far as its options depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Bedrock,
    Fixture,
    Connection {
        protocol: Protocol,
        preset: Option<Preset>,
    },
}

impl Shape {
    /// The inline provider, or the connection's protocol and preset.
    pub fn of(model: &ModelConfig, row: Option<&connection::Row>) -> Self {
        match (row, model.provider) {
            (Some(r), _) => Self::Connection {
                protocol: r.protocol,
                preset: r.preset,
            },
            (None, Some(ProviderKind::HttpFixture)) => Self::Fixture,
            (None, _) => Self::Bedrock,
        }
    }

    /// The `provider_options` namespace this resource's adapter reads.
    fn namespace(self) -> Option<&'static str> {
        match self {
            Self::Connection { protocol, .. } => match protocol {
                Protocol::OpenaiCompatible => Some("openai_compatible"),
                Protocol::Anthropic => Some("anthropic"),
                Protocol::Gemini => Some("gemini"),
                _ => None,
            },
            Self::Bedrock | Self::Fixture => None,
        }
    }

    fn provider_option(self, name: &str) -> Option<&'static provider_options::Spec> {
        let Self::Connection { protocol, preset } = self else {
            return None;
        };
        provider_options::available(protocol, preset).find(|s| s.name == name)
    }

    /// Whether this protocol adapter supports native tool / function calling.
    pub fn supports_tools(self) -> bool {
        !matches!(
            self,
            Self::Connection {
                protocol: Protocol::Cohere,
                ..
            }
        )
    }

    /// Fail closed before admission/dispatch if a chat request uses tool features this
    /// provider/preset cannot faithfully enforce.
    pub fn check_tools(
        self,
        messages: &[crate::model::Message],
        tools: &[crate::model::ToolDefinition],
        tool_choice: Option<&crate::model::ToolChoice>,
        parallel_tool_calls: Option<bool>,
        has_tool_history: bool,
    ) -> ApiResult<()> {
        let uses_tools = !tools.is_empty() || has_tool_history || parallel_tool_calls.is_some();
        if !uses_tools {
            return Ok(());
        }
        if !self.supports_tools() {
            return Err(ApiError::with_message(
                Code::UnsupportedCapability,
                "This model provider does not support tool calling.",
            )
            .field("/tools"));
        }
        let structured_replay = matches!(
            self,
            Self::Bedrock
                | Self::Connection {
                    protocol: Protocol::Anthropic | Protocol::Gemini,
                    ..
                }
        );
        if structured_replay
            && messages.iter().any(|m| {
                m.tool_calls.iter().any(|tc| {
                    crate::model::tools::has_lossy_json_number(&tc.arguments)
                        || crate::model::tools::parse_arguments_object(&tc.arguments).is_err()
                })
            })
        {
            return Err(ApiError::with_message(
                Code::UnsupportedCapability,
                "This model provider cannot faithfully represent one or more replayed tool call arguments.",
            )
            .field("/messages"));
        }
        if self == Self::Bedrock
            && tools
                .iter()
                .any(|t| crate::model::tools::has_lossy_json_number(&t.parameters.to_string()))
        {
            return Err(ApiError::with_message(
                Code::UnsupportedCapability,
                "Bedrock cannot faithfully represent numeric constraints in tool schemas outside 64-bit precision.",
            )
            .field("/tools"));
        }
        let any_strict = tools.iter().any(|t| t.strict == Some(true));
        if any_strict {
            let strict_ok = match self {
                Self::Fixture => true,
                Self::Connection {
                    protocol: Protocol::OpenaiCompatible,
                    preset,
                } => connection::structured_output(preset),
                _ => false,
            };
            if !strict_ok {
                return Err(ApiError::with_message(
                    Code::UnsupportedCapability,
                    "This model provider does not enforce strict function schemas.",
                )
                .field("/tools"));
            }
        }
        if parallel_tool_calls == Some(false) {
            let parallel_ok = matches!(
                self,
                Self::Fixture
                    | Self::Connection {
                        protocol: Protocol::OpenaiCompatible | Protocol::Anthropic,
                        ..
                    }
            );
            if !parallel_ok {
                return Err(ApiError::with_message(
                    Code::UnsupportedCapability,
                    "This model provider does not support parallel_tool_calls=false.",
                )
                .field("/parallel_tool_calls"));
            }
        }
        if self == Self::Bedrock
            && has_tool_history
            && (tools.is_empty() || matches!(tool_choice, Some(crate::model::ToolChoice::None)))
        {
            return Err(ApiError::with_message(
                Code::UnsupportedCapability,
                "Bedrock requires tool definitions (and does not support tool_choice 'none') when messages include tool call history.",
            )
            .field("/tools"));
        }
        Ok(())
    }

    /// Whether the embed purpose changes what the provider is sent (Cohere, Gemini).
    fn purpose_applied(self) -> bool {
        matches!(
            self,
            Self::Connection {
                protocol: Protocol::Cohere | Protocol::Gemini,
                ..
            }
        )
    }

    /// Native usage counts this adapter reports, by the provider's field path.
    fn native_usage(self) -> &'static [&'static str] {
        match self {
            Self::Connection { protocol, .. } => match protocol {
                Protocol::OpenaiCompatible => &[
                    "prompt_tokens_details.cached_tokens",
                    "completion_tokens_details.reasoning_tokens",
                ],
                Protocol::Anthropic => &[
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                    "output_tokens_details.thinking_tokens",
                ],
                Protocol::Gemini => &[
                    "cachedContentTokenCount",
                    "thoughtsTokenCount",
                    "toolUsePromptTokenCount",
                ],
                Protocol::Cohere => &["tokens.input_tokens", "tokens.output_tokens", "cached_tokens"],
                Protocol::Bedrock => BEDROCK_USAGE,
                _ => &[],
            },
            Self::Bedrock => BEDROCK_USAGE,
            Self::Fixture => &[],
        }
    }
}

const BEDROCK_USAGE: &[&str] = &["cacheReadInputTokens", "cacheWriteInputTokens"];

/// Check a resource's capability flags when a revision is saved: each enabled provider option
/// exists on this connection's preset, once.
pub fn check_flags(model: &ModelConfig, shape: Shape) -> Result<(), String> {
    let flags = model
        .generate
        .as_ref()
        .map_or(&[][..], |g| &g.provider_options[..]);
    for (i, name) in flags.iter().enumerate() {
        if flags[..i].contains(name) {
            return Err(format!("generate.provider_options lists {name:?} twice"));
        }
        if shape.provider_option(name).is_none() {
            return Err(format!(
                "generate.provider_options: {name:?} is not available on this resource's connection preset"
            ));
        }
    }
    Ok(())
}

/// Admission: every provider option in a generate body is in this resource's namespace,
/// enabled by the resource, available on its preset, and within its documented range.
pub fn check_generate(
    model: &ModelConfig,
    shape: Shape,
    options: Option<&ProviderOptions>,
    max_tokens: u32,
) -> ApiResult<()> {
    let Some(opts) = options else {
        return Ok(());
    };
    let ns = shape.namespace();
    for present in opts.namespaces() {
        if Some(present) != ns {
            let fix = match ns {
                Some(ns) => format!(
                    "This resource's connection reads provider_options.{ns}; move the options there or remove them."
                ),
                None => "This resource takes no provider options; remove provider_options.".to_owned(),
            };
            return Err(ApiError::unsupported_option(
                format!("/provider_options/{present}"),
                fix,
            ));
        }
    }
    let flags = model
        .generate
        .as_ref()
        .map_or(&[][..], |g| &g.provider_options[..]);
    for (namespace, name) in opts.set() {
        let pointer = format!("/provider_options/{namespace}/{}", escape(name));
        if !flags.iter().any(|f| f == name) || shape.provider_option(name).is_none() {
            return Err(ApiError::unsupported_option(
                pointer,
                format!("This resource does not enable {name}; GET /_mw/api/v1/app lists its options."),
            ));
        }
    }
    if let Some(Thinking::Enabled { budget_tokens }) = opts.anthropic.as_ref().and_then(|a| a.thinking)
        && (budget_tokens < MIN_THINKING_BUDGET || budget_tokens >= max_tokens)
    {
        return Err(
            ApiError::validation("thinking budget_tokens is outside its range")
                .field("/provider_options/anthropic/thinking/budget_tokens")
                .fix("Use a budget_tokens of at least 1024 and below max_tokens."),
        );
    }
    if let Some(c) = opts.gemini.as_ref().and_then(|g| g.thinking_config) {
        let pointer = "/provider_options/gemini/thinkingConfig";
        if c.thinking_budget.is_some() && c.thinking_level.is_some() {
            return Err(
                ApiError::validation("thinkingConfig sets both thinkingBudget and thinkingLevel")
                    .field(pointer)
                    .fix("Send either thinkingBudget or thinkingLevel, not both."),
            );
        }
        if c.thinking_budget
            .is_some_and(|b| !(-1..=MAX_GEMINI_BUDGET).contains(&b))
        {
            return Err(ApiError::validation("thinkingBudget is outside its range")
                .field(format!("{pointer}/thinkingBudget"))
                .fix("Use -1 (dynamic), 0 (off) or a budget up to 32768."));
        }
        // Vertex AI does not document that thought tokens count inside `maxOutputTokens`, so a
        // budget that could exceed the output cap (dynamic, or not below it) is refused there:
        // the reservation counts only the output cap (CAPABILITIES.md).
        let vertex = matches!(
            shape,
            Shape::Connection {
                preset: Some(Preset::VertexAi),
                ..
            }
        );
        if vertex
            && c.thinking_budget
                .is_some_and(|b| b == -1 || i64::from(b) >= i64::from(max_tokens))
        {
            return Err(
                ApiError::validation("thinkingBudget must be below max_tokens on Vertex AI")
                    .field(format!("{pointer}/thinkingBudget"))
                    .fix(
                        "On Vertex AI, send a thinkingBudget from 0 to max_tokens - 1, or use thinkingLevel.",
                    ),
            );
        }
    }
    Ok(())
}

/// Admission for embed: `dimensions`, when sent, must be the resource's.
pub fn check_embed(model: &ModelConfig, dimensions: Option<u32>) -> ApiResult<()> {
    match (dimensions, &model.embed) {
        (Some(asked), Some(e)) if asked != e.dimensions => Err(ApiError::unsupported_option(
            "/dimensions",
            format!(
                "This resource returns {} dimensions; omit dimensions or send {}.",
                e.dimensions, e.dimensions
            ),
        )),
        _ => Ok(()),
    }
}

fn native(shape: Shape) -> Value {
    json!({ "finish_reason": shape != Shape::Fixture, "usage": shape.native_usage() })
}

/// The matrix: one entry per operation the resource serves (all of them for operators; the
/// granted ones for an app).
pub fn matrix(model: &ModelConfig, shape: Shape, limits: &Limits, ops: &[Operation]) -> Value {
    let mut out = Map::new();
    let has = |op: Operation| ops.contains(&op);
    if let Some(g) = model.generate.as_ref().filter(|_| has(Operation::ModelGenerate)) {
        let mut opts = Map::new();
        for name in &g.provider_options {
            if let Some(spec) = shape.provider_option(name) {
                let ns = opts.entry(spec.namespace).or_insert_with(|| json!({}));
                ns[spec.name] = (spec.schema)();
            }
        }
        out.insert(
            "model.generate".into(),
            json!({
                "options": {
                    "system": { "type": "string" },
                    "messages": { "type": "array", "minItems": 1, "maxItems": kernel::config::MODEL_MAX_ITEMS },
                    "max_tokens": { "type": "integer", "minimum": 1, "maximum": limits.model_max_output_tokens },
                    "provider_options": opts,
                },
                "max_input_chars": limits.model_max_input_chars,
                "native": native(shape),
            }),
        );
    }
    if let Some(e) = model.embed.as_ref().filter(|_| has(Operation::ModelEmbed)) {
        out.insert(
            "model.embed".into(),
            json!({
                "options": {
                    "inputs": { "type": "array", "minItems": 1, "maxItems": kernel::config::MODEL_MAX_ITEMS },
                    "purpose": { "enum": ["document", "query"], "default": "document", "applied": shape.purpose_applied() },
                    "dimensions": { "const": e.dimensions },
                },
                "dimensions": e.dimensions,
                "max_input_chars": limits.model_max_input_chars,
                "native": { "finish_reason": false, "usage": embed_usage(shape) },
            }),
        );
    }
    if let Some(d) = model.decide.as_ref().filter(|_| has(Operation::ModelDecide)) {
        out.insert(
            "model.decide".into(),
            json!({
                "options": { "input": { "type": "string", "minLength": 1 }, "context": { "type": "string" } },
                "output": d.app_view(),
                "max_tokens": d.max_tokens(limits.model_max_output_tokens),
                "max_input_chars": limits.model_max_input_chars,
                "native": native(shape),
            }),
        );
    }
    Value::Object(out)
}

/// Native usage counts embed responses report.
fn embed_usage(shape: Shape) -> &'static [&'static str] {
    match shape {
        Shape::Connection { protocol, preset } => match protocol {
            Protocol::OpenaiCompatible => &["prompt_tokens", "total_tokens"],
            Protocol::Cohere => &["billed_units.input_tokens", "tokens.input_tokens"],
            Protocol::Gemini if preset != Some(Preset::VertexAi) => &["promptTokenCount"],
            _ => &[],
        },
        _ => &[],
    }
}

/// The shape of a model resource, reading its connection row when it has one. A missing row is
/// an internal error, as at admission (`connection::resolve`), never another shape.
pub async fn shape_of(conn: &mut sqlx::PgConnection, model: &ModelConfig) -> ApiResult<Shape> {
    let row = match &model.connection {
        Some(id) => Some(
            connection::load(conn, id)
                .await?
                .ok_or_else(|| ApiError::internal("model resource names a missing connection"))?,
        ),
        None => None,
    };
    Ok(Shape::of(model, row.as_ref()))
}

/// `GET /api/v1/admin/resources/{id}/capabilities`: the current revision's matrix, plus the
/// provider options its connection could enable.
#[utoipa::path(get, path = "/api/v1/admin/resources/{id}/capabilities", tag = "resources", params(("id" = String, Path)), responses((status = 200, description = "The capability matrix and the provider options its connection could enable", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn admin(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    _op: Operator,
    PathArgs(id): PathArgs<String>,
) -> ApiResult<Json<Value>> {
    let mut conn = state.kernel.db.acquire().await?;
    let rev: i32 = sqlx::query_scalar("SELECT current_revision FROM resources WHERE id = $1")
        .bind(&id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ctx.err(Code::NotFound))?;
    let (_, cfg, _) = load_revision(&mut conn, &id, rev).await?;
    if let ResourceConfig::Vector(v) = &cfg {
        let protocol = match &v.connection {
            Some(c) => Some(
                connection::load(&mut conn, c)
                    .await?
                    .ok_or_else(|| ApiError::internal("vector resource names a missing connection"))?
                    .protocol,
            ),
            None => None,
        };
        let limits = &state.kernel.config.limits;
        return Ok(Json(json!({
            "id": id,
            "revision": rev,
            "capabilities": crate::search::view::matrix(v, protocol, limits),
            "available_provider_options": {},
        })));
    }
    let ResourceConfig::Model(model) = &cfg else {
        return Err(ctx
            .err(Code::UnsupportedCapability)
            .fix("SQL resources have no capability matrix; their named operations are listed instead."));
    };
    let shape = shape_of(&mut conn, model).await?;
    let available: Map<String, Value> = match shape {
        Shape::Connection { protocol, preset } => provider_options::available(protocol, preset)
            .map(|s| {
                (
                    s.name.to_owned(),
                    json!({ "namespace": s.namespace, "schema": (s.schema)() }),
                )
            })
            .collect(),
        _ => Map::new(),
    };
    Ok(Json(json!({
        "id": id,
        "revision": rev,
        "capabilities": matrix(model, shape, &state.kernel.config.limits, &Operation::ALL),
        "available_provider_options": available,
    })))
}

#[cfg(test)]
mod tests;

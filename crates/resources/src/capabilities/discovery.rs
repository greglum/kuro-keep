use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Code, PathArgs,
    authz::Operation,
    config::Limits,
    context::{Operator, RequestCtx},
};
use serde_json::{Map, Value, json};

use super::{Shape, provider_options};
use crate::{
    config::{ModelConfig, ResourceConfig, load_revision},
    connection::{self, Preset, Protocol},
    state::State,
};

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
                    "messages": { "type": "array", "minItems": 1, "maxItems": limits.model_max_items },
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
                    "inputs": { "type": "array", "minItems": 1, "maxItems": limits.model_max_items },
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

//! Operator grant administration for the four grant types, plus the publisher check other
//! crates use. Revocation deletes the row, so the next `kernel::authz::authorize` call fails.

use axum::{Json, extract::State, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params,
    audit::{self, Event},
    authz::Operation,
    context::{Operator, RequestCtx},
    id::is_valid_id,
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::AccessState;

/// Whether the principal publishes releases for the app.
pub async fn is_publisher(
    conn: &mut PgConnection,
    principal_id: Uuid,
    app_id: &str,
) -> Result<bool, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM app_publishers WHERE principal_id = $1 AND app_id = $2)",
    )
    .bind(principal_id)
    .bind(app_id)
    .fetch_one(&mut *conn)
    .await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantSpec {
    #[serde(rename = "type")]
    kind: String,
    principal_id: Option<Uuid>,
    app_id: Option<String>,
    resource_id: Option<String>,
    operation: Option<String>,
}

/// A grant with exactly the fields its type uses.
enum Grant {
    UserApp(Uuid, String),
    Publisher(Uuid, String),
    AppResource(String, String, Operation),
    UserResource(Uuid, String, Operation),
}

impl Grant {
    fn parse(s: &GrantSpec) -> Result<Self, String> {
        let op = || {
            s.operation.as_deref().and_then(Operation::parse).ok_or_else(|| {
                "operation must be sql.query, vector.search, search.query, model.generate, model.embed or model.decide"
                    .to_owned()
            })
        };
        let id = |v: &Option<String>, name: &str| match v {
            Some(v) if is_valid_id(v) => Ok(v.clone()),
            _ => Err(format!("{name} is required and must be a valid id")),
        };
        let principal = || {
            s.principal_id
                .ok_or_else(|| "principal_id is required".to_owned())
        };
        let unused = |present: bool, name: &str| {
            if present {
                Err(format!("{name} is not used by this grant type"))
            } else {
                Ok(())
            }
        };
        Ok(match s.kind.as_str() {
            "user_app" | "publisher" => {
                unused(
                    s.resource_id.is_some() || s.operation.is_some(),
                    "resource_id/operation",
                )?;
                let (p, a) = (principal()?, id(&s.app_id, "app_id")?);
                if s.kind == "user_app" {
                    Self::UserApp(p, a)
                } else {
                    Self::Publisher(p, a)
                }
            }
            "app_resource" => {
                unused(s.principal_id.is_some(), "principal_id")?;
                Self::AppResource(
                    id(&s.app_id, "app_id")?,
                    id(&s.resource_id, "resource_id")?,
                    op()?,
                )
            }
            "user_resource" => {
                unused(s.app_id.is_some(), "app_id")?;
                Self::UserResource(principal()?, id(&s.resource_id, "resource_id")?, op()?)
            }
            _ => return Err("type must be user_app, app_resource, user_resource or publisher".into()),
        })
    }

    fn type_name(&self) -> &'static str {
        match self {
            Self::UserApp(..) => "user_app",
            Self::Publisher(..) => "publisher",
            Self::AppResource(..) => "app_resource",
            Self::UserResource(..) => "user_resource",
        }
    }

    fn resource(&self) -> Option<(&str, Operation)> {
        match self {
            Self::AppResource(_, r, o) | Self::UserResource(_, r, o) => Some((r, *o)),
            _ => None,
        }
    }

    fn describe(&self) -> Value {
        match self {
            Self::UserApp(p, a) | Self::Publisher(p, a) => json!({ "principal_id": p, "app_id": a }),
            Self::AppResource(a, r, o) => json!({ "app_id": a, "resource_id": r, "operation": o.as_str() }),
            Self::UserResource(p, r, o) => {
                json!({ "principal_id": p, "resource_id": r, "operation": o.as_str() })
            }
        }
    }

    fn query(
        &self,
        insert: bool,
        actor: Uuid,
    ) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
        let sql = match (self, insert) {
            (Self::UserApp(..), true) => {
                "INSERT INTO user_app_access (principal_id, app_id, granted_by) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
            }
            (Self::UserApp(..), false) => {
                "DELETE FROM user_app_access WHERE principal_id = $1 AND app_id = $2"
            }
            (Self::Publisher(..), true) => {
                "INSERT INTO app_publishers (principal_id, app_id, granted_by) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
            }
            (Self::Publisher(..), false) => {
                "DELETE FROM app_publishers WHERE principal_id = $1 AND app_id = $2"
            }
            (Self::AppResource(..), true) => {
                "INSERT INTO app_resource_grants (app_id, resource_id, operation, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING"
            }
            (Self::AppResource(..), false) => {
                "DELETE FROM app_resource_grants WHERE app_id = $1 AND resource_id = $2 AND operation = $3"
            }
            (Self::UserResource(..), true) => {
                "INSERT INTO user_resource_grants (principal_id, resource_id, operation, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING"
            }
            (Self::UserResource(..), false) => {
                "DELETE FROM user_resource_grants WHERE principal_id = $1 AND resource_id = $2 AND operation = $3"
            }
        };
        let q = sqlx::query(sql);
        let q = match self {
            Self::UserApp(p, a) | Self::Publisher(p, a) => q.bind(*p).bind(a.as_str()),
            Self::AppResource(a, r, o) => q.bind(a.as_str()).bind(r.as_str()).bind(o.as_str()),
            Self::UserResource(p, r, o) => q.bind(*p).bind(r.as_str()).bind(o.as_str()),
        };
        if insert { q.bind(actor) } else { q }
    }
}

/// Apply one grant change in a transaction with its audit event.
async fn change(
    st: &AccessState,
    ctx: &RequestCtx,
    actor: Uuid,
    spec: &GrantSpec,
    insert: bool,
) -> ApiResult<bool> {
    let action = if insert { "grant.create" } else { "grant.delete" };
    let grant = match Grant::parse(spec) {
        Ok(g) => g,
        Err(m) => {
            audit::refused(
                &st.kernel.db,
                actor,
                ctx.id,
                action,
                ("grant", &spec.kind),
                json!({ "reason": "validation_failed" }),
            )
            .await;
            return Err(ApiError::validation(m));
        }
    };
    let mut tx = st.kernel.db.begin().await?;
    if insert && let Some((resource, op)) = grant.resource() {
        let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM resources WHERE id = $1")
            .bind(resource)
            .fetch_optional(&mut *tx)
            .await?;
        let refusal = match kind {
            None => Some(ApiError::with_message(Code::NotFound, "Resource not found.")),
            Some(k) if k != op.kind() => Some(ApiError::validation(format!(
                "operation {} does not apply to a {k} resource",
                op.as_str()
            ))),
            Some(_) => None,
        };
        if let Some(err) = refusal {
            drop(tx);
            audit::refused(
                &st.kernel.db,
                actor,
                ctx.id,
                action,
                ("grant", grant.type_name()),
                json!({ "reason": err.code.as_str() }),
            )
            .await;
            return Err(err);
        }
    }
    let result = grant.query(insert, actor).execute(&mut *tx).await;
    let affected = match result {
        Ok(r) => r.rows_affected(),
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.is_foreign_key_violation()) =>
        {
            drop(tx);
            audit::refused(
                &st.kernel.db,
                actor,
                ctx.id,
                action,
                ("grant", grant.type_name()),
                json!({ "reason": "not_found" }),
            )
            .await;
            return Err(ApiError::with_message(
                Code::NotFound,
                "Principal, app or resource not found.",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    if !insert && affected == 0 {
        return Err(ApiError::with_message(Code::NotFound, "No such grant."));
    }
    let mut detail = grant.describe();
    detail["changed"] = json!(affected > 0);
    let event = Event::success(actor, ctx.id, action, ("grant", grant.type_name()), detail);
    audit::record(&mut *tx, event).await?;
    tx.commit().await?;
    Ok(affected > 0)
}

#[utoipa::path(post, path = "/api/v1/admin/grants", tag = "grants", request_body = serde_json::Value, responses((status = 201, description = "Created (`200 {created: false}` when it existed)", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn create(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(spec): Body<GrantSpec>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let created = change(&st, &ctx, actor.principal.id, &spec, true).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(json!({ "created": created }))))
}

#[utoipa::path(delete, path = "/api/v1/admin/grants", tag = "grants", request_body = serde_json::Value, responses((status = 204, description = "Removed"), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn remove(
    State(st): State<AccessState>,
    ctx: RequestCtx,
    Operator(actor): Operator,
    Body(spec): Body<GrantSpec>,
) -> ApiResult<StatusCode> {
    change(&st, &ctx, actor.principal.id, &spec, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    #[serde(rename = "type")]
    kind: String,
    principal_id: Option<Uuid>,
    app_id: Option<String>,
    resource_id: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

#[utoipa::path(get, path = "/api/v1/admin/grants", tag = "grants", responses((status = 200, description = "Paged grants of one type", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub(crate) async fn list(
    State(st): State<AccessState>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    // The order is grant time, then the primary key, as each table's `<table>_granted` index has it.
    let (table, key, has_principal, has_app, has_resource) = match q.kind.as_str() {
        "user_app" => ("user_app_access", "principal_id, app_id", true, true, false),
        "publisher" => ("app_publishers", "app_id, principal_id", true, true, false),
        "app_resource" => (
            "app_resource_grants",
            "app_id, resource_id, operation",
            false,
            true,
            true,
        ),
        "user_resource" => (
            "user_resource_grants",
            "principal_id, resource_id, operation",
            true,
            false,
            true,
        ),
        _ => {
            return Err(ApiError::validation(
                "type must be user_app, app_resource, user_resource or publisher",
            ));
        }
    };
    if (q.principal_id.is_some() && !has_principal)
        || (q.app_id.is_some() && !has_app)
        || (q.resource_id.is_some() && !has_resource)
    {
        return Err(ApiError::validation("a filter does not apply to this grant type"));
    }
    let offset: i64 = match q.cursor.as_deref() {
        None => 0,
        Some(c) => c
            .parse()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| ApiError::validation("cursor is invalid"))?,
    };
    let limit = page_limit(q.limit);
    // Each sent filter is its own statement text, so a cached generic plan can use its index; an
    // unsent one only types its parameter. Table and column names come from the fixed match
    // above, never from input.
    let filter = |sent: bool, col: &str, n: u8, ty: &str| {
        if sent {
            format!(" AND {col} = ${n}")
        } else {
            format!(" AND ${n}::{ty} IS NULL")
        }
    };
    // Only the page's rows become JSON; the rows OFFSET skips are read from the index and dropped.
    let sql = format!(
        "SELECT to_jsonb(t) FROM (SELECT * FROM {table} WHERE true{}{}{}
                                   ORDER BY granted_at, {key} OFFSET $4 LIMIT $5) t
          ORDER BY granted_at, {key}",
        filter(q.principal_id.is_some(), "principal_id", 1, "uuid"),
        filter(q.app_id.is_some(), "app_id", 2, "text"),
        filter(q.resource_id.is_some(), "resource_id", 3, "text"),
    );
    let items: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(q.principal_id)
        .bind(q.app_id)
        .bind(q.resource_id)
        .bind(offset)
        .bind(limit)
        .fetch_all(&st.kernel.db)
        .await?;
    let next = (items.len() as i64 == limit).then(|| (offset + limit).to_string());
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}

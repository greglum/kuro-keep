//! Operator corpus grants: `app` (app may search a corpus), `user` (user may search it) and
//! `document` (user may see one restricted document). Search needs app and user grants.

use axum::{Json, extract::State as AxState, http::StatusCode};
use kernel::{
    ApiError, ApiResult, Body, Code, Params,
    audit::{self, Event},
    context::{Operator, RequestCtx},
    page_limit,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::State;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBody {
    #[serde(rename = "type")]
    kind: String,
    resource: String,
    corpus: String,
    app: Option<String>,
    principal: Option<Uuid>,
    group: Option<String>,
    document: Option<String>,
}

#[derive(Deserialize)]
pub struct ListQuery {
    resource: Option<String>,
    limit: Option<i64>,
    /// Opaque to clients: the sort key of the last grant on the previous page.
    cursor: Option<String>,
}

/// One grant type's rows for the list: its sort key `(resource, corpus, type, who, document)`
/// as columns and as the JSON text a cursor carries, then the item. `who` is the app or the
/// principal as text (a uuid's text sorts as the uuid does) and `document` is empty for app and
/// user grants. Each arm reads its `(resource_id, corpus, ...)` index in order and stops at the
/// page size; the cursor clause starts the index range at the cursor's resource and corpus.
/// `who` is aliased in every arm so each arm's `ORDER BY principal_id` names the uuid column
/// (index order), not the text output column a bare `principal_id::text` would be named.
const ARMS: [(&str, &str, &str, &str); 4] = [
    (
        "app",
        "app_id",
        "''",
        "SELECT resource_id, corpus, 'app' AS type, app_id AS who, '' AS document,
                jsonb_build_object('type', 'app', 'resource', resource_id, 'corpus', corpus, 'app', app_id,
                                   'granted_at', granted_at) AS item
           FROM app_corpus_grants WHERE {resource} AND {after} ORDER BY resource_id, corpus, app_id",
    ),
    (
        "user",
        "principal_id::text",
        "''",
        "SELECT resource_id, corpus, 'user', principal_id::text AS who, '',
                jsonb_build_object('type', 'user', 'resource', resource_id, 'corpus', corpus,
                                   'principal', principal_id, 'granted_at', granted_at)
           FROM user_corpus_grants WHERE {resource} AND {after} ORDER BY resource_id, corpus, principal_id",
    ),
    (
        "group",
        "group_id",
        "''",
        "SELECT resource_id, corpus, 'group', group_id AS who, '',
                jsonb_build_object('type', 'group', 'resource', resource_id, 'corpus', corpus,
                                   'group', group_id, 'granted_at', granted_at)
           FROM group_corpus_grants WHERE {resource} AND {after} ORDER BY resource_id, corpus, group_id",
    ),
    (
        "document",
        "principal_id::text",
        "document_id",
        "SELECT resource_id, corpus, 'document', principal_id::text AS who, document_id,
                jsonb_build_object('type', 'document', 'resource', resource_id, 'corpus', corpus,
                                   'principal', principal_id, 'document', document_id, 'granted_at', granted_at)
           FROM document_grants WHERE {resource} AND {after} ORDER BY resource_id, corpus, principal_id, document_id",
    ),
];

/// The list statement for the filters sent. As in `admin_ledger`, an absent filter only types
/// its parameter, so a cached generic plan never trades an index for a `$n IS NULL OR` scan.
fn list_sql(resource: bool, cursor: bool) -> String {
    let arms: Vec<String> = ARMS
        .iter()
        .map(|(kind, who, document, sql)| {
            let after = if cursor {
                format!(
                    "(resource_id, corpus) >= ($2, $3)
                     AND (resource_id, corpus, '{kind}', {who}, {document}) > ($2, $3, $4, $5, $6)"
                )
            } else {
                "$2::text IS NULL AND $3::text IS NULL AND $4::text IS NULL AND $5::text IS NULL AND $6::text IS NULL"
                    .to_owned()
            };
            let filter = if resource { "resource_id = $1" } else { "$1::text IS NULL" };
            format!("({} LIMIT $7)", sql.replace("{resource}", filter).replace("{after}", &after))
        })
        .collect();
    format!(
        "SELECT jsonb_build_array(resource_id, corpus, type, who, document)::text, item
           FROM ({}) g
          ORDER BY resource_id, corpus, type, who, document LIMIT $7",
        arms.join(" UNION ALL ")
    )
}

#[utoipa::path(get, path = "/api/v1/admin/corpus-grants", tag = "corpus-grants", responses((status = 200, description = "Paged corpus grants, optionally of one resource", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    let limit = page_limit(q.limit);
    let after: Option<[String; 5]> = q
        .cursor
        .as_deref()
        .map(serde_json::from_str::<[String; 5]>)
        .transpose()
        .ok()
        // PostgreSQL text cannot hold a NUL byte; refuse it here rather than fail at execution.
        .filter(|a| !a.iter().flatten().any(|s| s.contains('\0')))
        .ok_or_else(|| {
            ApiError::validation("The cursor is invalid.")
                .fix("Send back the cursor of the previous page unchanged, or none for the first page.")
        })?;
    let sql = list_sql(q.resource.is_some(), after.is_some());
    let [r, c, t, w, d] = after.map(|a| a.map(Some)).unwrap_or_default();
    let rows: Vec<(String, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(q.resource)
        .bind(r)
        .bind(c)
        .bind(t)
        .bind(w)
        .bind(d)
        .bind(limit)
        .fetch_all(&state.kernel.db)
        .await?;
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.0.clone()))
        .flatten();
    let items: Vec<Value> = rows.into_iter().map(|r| r.1).collect();
    Ok(Json(json!({ "items": items, "next_cursor": next })))
}

#[utoipa::path(post, path = "/api/v1/admin/corpus-grants", tag = "corpus-grants", request_body = serde_json::Value, responses((status = 201, description = "Created (`200` with `changed: 0` when it existed)", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn grant(
    state: AxState<State>,
    ctx: RequestCtx,
    op: Operator,
    body: Body<GrantBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (created, detail) = change(state, ctx, op, body, true).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(detail)))
}

#[utoipa::path(delete, path = "/api/v1/admin/corpus-grants", tag = "corpus-grants", request_body = serde_json::Value, responses((status = 200, description = "The change", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn revoke(
    state: AxState<State>,
    ctx: RequestCtx,
    op: Operator,
    body: Body<GrantBody>,
) -> ApiResult<Json<Value>> {
    let (_, detail) = change(state, ctx, op, body, false).await?;
    Ok(Json(detail))
}

async fn change(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    Body(b): Body<GrantBody>,
    add: bool,
) -> ApiResult<(bool, Value)> {
    let actor = op.principal.id;
    let action = if add {
        "corpus_grant.create"
    } else {
        "corpus_grant.delete"
    };
    let target = format!("{}/{}", b.resource, b.corpus);
    let db = &state.kernel.db;
    let result = async {
        let (r, c) = (&b.resource, &b.corpus);
        if add {
            if !crate::search::config::is_corpus_id(c) {
                return Err(ApiError::validation(
                    "corpus must be 1-64 ASCII letters, digits, '-' or '_'",
                )
                .field("/corpus"));
            }
        } else if c.is_empty() || c.contains('\0') {
            return Err(ApiError::validation("corpus must not be empty").field("/corpus"));
        }
        if let Some(g) = b.group.as_deref()
            && !kernel::id::is_valid_id(g)
        {
            return Err(kernel::id::invalid_id().field("/group"));
        }
        let q = match (b.kind.as_str(), &b.app, b.principal, &b.group, &b.document, add) {
            ("app", Some(app), None, None, None, true) => sqlx::query(
                "INSERT INTO app_corpus_grants (app_id, resource_id, corpus, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            )
            .bind(app)
            .bind(r)
            .bind(c)
            .bind(actor),
            ("app", Some(app), None, None, None, false) => {
                sqlx::query("DELETE FROM app_corpus_grants WHERE app_id = $1 AND resource_id = $2 AND corpus = $3")
                    .bind(app)
                    .bind(r)
                    .bind(c)
            }
            ("user", None, Some(p), None, None, true) => sqlx::query(
                "INSERT INTO user_corpus_grants (principal_id, resource_id, corpus, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            )
            .bind(p)
            .bind(r)
            .bind(c)
            .bind(actor),
            ("user", None, Some(p), None, None, false) => {
                sqlx::query("DELETE FROM user_corpus_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3")
                    .bind(p)
                    .bind(r)
                    .bind(c)
            }
            ("group", None, None, Some(g), None, true) => sqlx::query(
                "INSERT INTO group_corpus_grants (group_id, resource_id, corpus, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            )
            .bind(g)
            .bind(r)
            .bind(c)
            .bind(actor),
            ("group", None, None, Some(g), None, false) => {
                sqlx::query("DELETE FROM group_corpus_grants WHERE group_id = $1 AND resource_id = $2 AND corpus = $3")
                    .bind(g)
                    .bind(r)
                    .bind(c)
            }
            ("document", None, Some(p), None, Some(d), true) => sqlx::query(
                "INSERT INTO document_grants (principal_id, resource_id, corpus, document_id, granted_by)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            )
            .bind(p)
            .bind(r)
            .bind(c)
            .bind(d)
            .bind(actor),
            ("document", None, Some(p), None, Some(d), false) => sqlx::query(
                "DELETE FROM document_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3 AND document_id = $4",
            )
            .bind(p)
            .bind(r)
            .bind(c)
            .bind(d),
            _ => return Err(ApiError::validation("type must be app (with app), user (with principal), group (with group) or document (with principal and document)")),
        };
        let mut tx = db.begin().await?;
        if add
            && b.kind == "document"
            && let Some(doc) = b.document.as_deref()
        {
            crate::ingest::lock_document(&mut tx, r, c, doc).await?;
            if crate::ingest::has_pending_deletion(&mut tx, r, c, doc).await? {
                return Err(ApiError::with_message(
                    Code::Conflict,
                    "This document is being deleted; retry once deletion completes.",
                ));
            }
        }
        let n = match q.execute(&mut *tx).await {
            Ok(r) => r.rows_affected(),
            Err(e)
                if e.as_database_error()
                    .is_some_and(|d| d.is_foreign_key_violation()) =>
            {
                return Err(ApiError::new(Code::NotFound));
            }
            Err(e) => return Err(e.into()),
        };
        let detail = json!({ "type": b.kind, "app": b.app, "principal": b.principal, "group": b.group, "document": b.document, "changed": n });
        audit::record(
            &mut *tx,
            Event::success(actor, ctx.id, action, ("corpus", &target), detail.clone()),
        )
        .await?;
        tx.commit().await?;
        Ok((n > 0, detail))
    }
    .await;
    match result {
        Ok(v) => Ok(v),
        Err(e) => Err(crate::admin_resources::refused(db, actor, action, ("corpus", &target), &ctx, e).await),
    }
}

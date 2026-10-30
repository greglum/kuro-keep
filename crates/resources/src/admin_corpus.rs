//! Operator corpus grants: `app` (app may search a corpus), `user` (user may search it) and
//! `document` (user may see one restricted document). Search needs app and user grants.

use axum::{Json, extract::State as AxState};
use kernel::{
    ApiError, ApiResult, Body, Code, Params,
    audit::{self, Event},
    context::{Operator, RequestCtx},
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
    document: Option<String>,
}

#[derive(Deserialize)]
pub struct ListQuery {
    resource: Option<String>,
}

#[utoipa::path(get, path = "/api/v1/admin/corpus-grants", tag = "corpus-grants", responses((status = 200, description = "Corpus grants of a resource", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn list(
    AxState(state): AxState<State>,
    _op: Operator,
    Params(q): Params<ListQuery>,
) -> ApiResult<Json<Value>> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('type', 'app', 'resource', resource_id, 'corpus', corpus, 'app', app_id, 'granted_at', granted_at)
           FROM app_corpus_grants WHERE ($1::text IS NULL OR resource_id = $1)
         UNION ALL
         SELECT jsonb_build_object('type', 'user', 'resource', resource_id, 'corpus', corpus, 'principal', principal_id, 'granted_at', granted_at)
           FROM user_corpus_grants WHERE ($1::text IS NULL OR resource_id = $1)
         UNION ALL
         SELECT jsonb_build_object('type', 'document', 'resource', resource_id, 'corpus', corpus, 'principal', principal_id,
                                   'document', document_id, 'granted_at', granted_at)
           FROM document_grants WHERE ($1::text IS NULL OR resource_id = $1)
         LIMIT 1000",
    )
    .bind(q.resource)
    .fetch_all(&state.kernel.db)
    .await?;
    Ok(Json(json!({ "items": rows })))
}

#[utoipa::path(post, path = "/api/v1/admin/corpus-grants", tag = "corpus-grants", request_body = serde_json::Value, responses((status = 200, description = "The change", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn grant(
    state: AxState<State>,
    ctx: RequestCtx,
    op: Operator,
    body: Body<GrantBody>,
) -> ApiResult<Json<Value>> {
    change(state, ctx, op, body, true).await
}

#[utoipa::path(delete, path = "/api/v1/admin/corpus-grants", tag = "corpus-grants", request_body = serde_json::Value, responses((status = 200, description = "The change", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn revoke(
    state: AxState<State>,
    ctx: RequestCtx,
    op: Operator,
    body: Body<GrantBody>,
) -> ApiResult<Json<Value>> {
    change(state, ctx, op, body, false).await
}

async fn change(
    AxState(state): AxState<State>,
    ctx: RequestCtx,
    Operator(op): Operator,
    Body(b): Body<GrantBody>,
    add: bool,
) -> ApiResult<Json<Value>> {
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
        let q = match (b.kind.as_str(), &b.app, b.principal, &b.document, add) {
            ("app", Some(app), None, None, true) => sqlx::query(
                "INSERT INTO app_corpus_grants (app_id, resource_id, corpus, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            )
            .bind(app)
            .bind(r)
            .bind(c)
            .bind(actor),
            ("app", Some(app), None, None, false) => {
                sqlx::query("DELETE FROM app_corpus_grants WHERE app_id = $1 AND resource_id = $2 AND corpus = $3")
                    .bind(app)
                    .bind(r)
                    .bind(c)
            }
            ("user", None, Some(p), None, true) => sqlx::query(
                "INSERT INTO user_corpus_grants (principal_id, resource_id, corpus, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            )
            .bind(p)
            .bind(r)
            .bind(c)
            .bind(actor),
            ("user", None, Some(p), None, false) => {
                sqlx::query("DELETE FROM user_corpus_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3")
                    .bind(p)
                    .bind(r)
                    .bind(c)
            }
            ("document", None, Some(p), Some(d), true) => sqlx::query(
                "INSERT INTO document_grants (principal_id, resource_id, corpus, document_id, granted_by)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            )
            .bind(p)
            .bind(r)
            .bind(c)
            .bind(d)
            .bind(actor),
            ("document", None, Some(p), Some(d), false) => sqlx::query(
                "DELETE FROM document_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3 AND document_id = $4",
            )
            .bind(p)
            .bind(r)
            .bind(c)
            .bind(d),
            _ => return Err(ApiError::validation("type must be app (with app), user (with principal) or document (with principal and document)")),
        };
        let mut tx = db.begin().await?;
        let n = q.execute(&mut *tx).await.map_err(|_| ApiError::new(Code::NotFound))?.rows_affected();
        let detail = json!({ "type": b.kind, "app": b.app, "principal": b.principal, "document": b.document, "changed": n });
        audit::record(
            &mut *tx,
            Event::success(actor, ctx.id, action, ("corpus", &target), detail.clone()),
        )
        .await?;
        tx.commit().await?;
        Ok(detail)
    }
    .await;
    match result {
        Ok(v) => Ok(Json(v)),
        Err(e) => {
            let detail = json!({ "code": e.code.as_str() });
            audit::refused(db, actor, ctx.id, action, ("corpus", &target), detail).await;
            Err(e)
        }
    }
}

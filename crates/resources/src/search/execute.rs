use axum::{http::HeaderMap, response::Response};
use kernel::{ApiError, ApiResult, Code, authz::Operation, sha256_hex};
use serde_json::json;

use super::{
    Found, Request, config,
    filter::{self, Checked, Op},
    managed, pgvector, store, vector_tier, view,
};
use crate::{
    config::ResourceConfig,
    paid,
    requests::{self, Ask},
    state::{Client, State},
    telemetry::record::{SearchOutcome, SpanScope},
};

/// Where one corpus lives once the grants passed.
pub(super) enum Target {
    Pgvector {
        pool: sqlx::PgPool,
        schema: String,
    },
    Store {
        wire: store::StoreWire,
        corpus: Box<config::StoreCorpus>,
        connection: String,
    },
}

/// `Ok(Err(response))` is an idempotent replay of an earlier answer.
pub(super) async fn search(
    state: &State,
    ask: &Ask<'_>,
    headers: &HeaderMap,
    b: Request,
) -> ApiResult<Result<Found, Response>> {
    let limits = &state.kernel.config.limits;
    let chars = b.query.chars().count();
    if b.corpus.is_empty() || b.corpus.len() > 64 {
        return Err(ApiError::validation("corpus and query are required and bounded")
            .field("/corpus")
            .fix("Send a corpus id from GET /_mw/api/v1/app."));
    }
    if chars == 0 || chars > limits.model_max_input_chars {
        return Err(ApiError::validation("corpus and query are required and bounded")
            .field("/query")
            .fix(format!(
                "Send a query of 1-{} characters.",
                limits.model_max_input_chars
            )));
    }
    let queue = paid::gate(state)?;
    let key = paid::key(state, headers)?;

    let db = &state.kernel.db;
    let mut tx = db.begin().await?;
    let admitted = requests::admit_in(&mut tx, ask).await?;
    let ResourceConfig::Vector(vcfg) = admitted.config.clone() else {
        return Err(ApiError::new(Code::UnsupportedCapability));
    };
    let restricted = corpus_scope(&mut tx, ask, &b.corpus).await?;
    // A store connection is read here, before anything is reserved: disabled is `503`.
    let store_wire = match &vcfg.connection {
        Some(id) => Some((
            id.clone(),
            store::resolve(&mut tx, id, state.kernel.config.dev_fixture_providers).await?,
        )),
        None => None,
    };
    tx.commit().await?;
    // The request row is committed `started`: from here `row` is its one owner. It closes the row
    // if this future is dropped (the client gone, or the request timeout) while the route, the
    // reservation, the embedding or the ranking runs, and otherwise once with the result below.
    // Managed search hands it to its owner task.
    let mut row = requests::OpenRow::new(state, ask.ctx.id);
    let start_ns = crate::telemetry::Telemetry::now_unix_nano();
    let search_trace = ask.ctx.trace.child();
    let inner_ctx = kernel::context::RequestCtx {
        trace: search_trace.clone(),
        ..ask.ctx.clone()
    };
    let inner_ask = Ask {
        ctx: &inner_ctx,
        ..*ask
    };
    let corpus_name = b.corpus.clone();
    let mut telemetry_owned = false;
    let result: ApiResult<Result<Found, Response>> = async {
        let ask = &inner_ask;
        let rev = admitted.snapshot.resource_revision;
        let (target, meta, declared) = match (vcfg.pgvector(), store_wire) {
            (Some((_, schema)), None) => {
                let Client::Pool(pool) = state.client(ask.resource, rev, &admitted.config).await? else {
                    return Err(ApiError::internal("vector resource built a non-pool client"));
                };
                crate::ingest::store::check_store_readable(&state.kernel.db, &pool, schema, ask.resource)
                    .await?;
                let meta = pgvector::corpus_meta(&pool, schema, &b.corpus)
                    .await?
                    .ok_or_else(|| ApiError::new(Code::NotFound))?;
                let schema = schema.to_owned();
                (
                    Target::Pgvector { pool, schema },
                    Some(meta),
                    pgvector::declared(),
                )
            }
            (None, Some((connection, wire))) => {
                if ask.op == Operation::VectorSearch {
                    return Err(ApiError::new(Code::UnsupportedCapability)
                        .fix("Search this store with POST /_mw/api/v1/search/{resource}/query."));
                }
                let corpus = vcfg
                    .corpora
                    .iter()
                    .find(|c| c.id == b.corpus)
                    .cloned()
                    .ok_or_else(|| ApiError::new(Code::NotFound))?;
                let declared = config::declared(&corpus);
                // A managed service embeds (or not) itself: no query embedding, no meta.
                let meta = match wire.protocol.is_managed() {
                    true => None,
                    false => Some(vector_tier::store_meta(&corpus)?),
                };
                let corpus = Box::new(corpus);
                (
                    Target::Store {
                        wire,
                        corpus,
                        connection,
                    },
                    meta,
                    declared,
                )
            }
            _ => return Err(ApiError::internal("vector resource has neither form")),
        };
        let max_k = vcfg
            .max_matches
            .unwrap_or(limits.vector_max_matches)
            .min(limits.vector_max_matches)
            .min(if meta.is_none() { managed::MAX_K } else { u32::MAX });
        if b.k == 0 || b.k > max_k {
            return Err(ApiError::validation(format!("k must be 1-{max_k}"))
                .field("/k")
                .fix(format!("Use a k from 1 to {max_k}.")));
        }
        let mut terms = filter::check(&b.filter, &declared, "/filter")?;
        if let Some(docs) = &b.documents {
            // The filter language's caps; an empty list stays allowed (it matches nothing).
            if docs.len() > filter::MAX_IN || docs.iter().any(|d| d.chars().count() > filter::MAX_STRING) {
                return Err(ApiError::validation("filters.documents is too large")
                    .field("/filters/documents")
                    .fix(format!(
                        "Send at most {} document ids of at most {} characters each.",
                        filter::MAX_IN,
                        filter::MAX_STRING
                    )));
            }
            terms.push(Checked {
                name: "document_id".into(),
                key: "id".into(),
                op: Op::In,
                values: docs.iter().map(|d| json!(d)).collect(),
            });
        }
        // The idempotency hash covers the request's own terms, not the operator's fixed filter.
        let filter_key: Vec<_> = terms
            .iter()
            .map(|t| (&t.name, t.op.as_str(), &t.values))
            .collect();
        let input_hash = sha256_hex(format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            ask.op.as_str(),
            ask.resource,
            b.corpus,
            b.k,
            json!(filter_key),
            b.query
        ));
        if let Target::Store { corpus, .. } = &target {
            check_store_grant_count(corpus, &restricted)?;
            // Checked on save; checked again so a stored revision cannot widen what it sends.
            let fixed = filter::check(&corpus.fixed_filter, &declared, "/fixed_filter")
                .map_err(|_| ApiError::internal("stored fixed filter fails its rules"))?;
            terms.splice(0..0, fixed);
        }

        match (target, meta) {
            (
                Target::Store {
                    wire,
                    corpus,
                    connection,
                },
                None,
            ) => {
                let price = vcfg
                    .micros_per_query
                    .ok_or_else(|| ApiError::internal("managed search resource has no price"))?;
                let otel = crate::telemetry::record::SearchSpanCtx::new(
                    ask,
                    &search_trace,
                    view::adapter(wire.protocol),
                    &corpus_name,
                    start_ns,
                );
                let ready = managed::Ready {
                    key,
                    queue,
                    revision: rev,
                    price,
                    query: b.query,
                    k: b.k,
                    terms,
                    input_hash,
                    restricted,
                    otel,
                    wire,
                    corpus,
                    auth: managed::AuthCtx {
                        app: ask.app.to_owned(),
                        principal: ask.principal,
                        resource: ask.resource.to_owned(),
                        op: ask.op,
                        connection,
                    },
                };
                managed::run(state, ask, ready, &mut row, &mut telemetry_owned).await
            }
            (target, Some(meta)) => {
                let ready = vector_tier::Ready {
                    key,
                    queue,
                    revision: rev,
                    corpus: b.corpus,
                    query: b.query,
                    k: b.k,
                    terms,
                    input_hash,
                    target,
                    meta,
                };
                vector_tier::run(state, ask, ready).await
            }
            _ => Err(ApiError::internal("a pgvector corpus has no embedding metadata")),
        }
    }
    .await;
    if !telemetry_owned {
        let (provider, hits, err) = match &result {
            Ok(Ok(f)) => (f.adapter, Some(f.hits.len()), None),
            Ok(Err(_)) => ("duplicate", None, None),
            Err(e) => ("unknown", None, Some(e.code.as_str())),
        };
        state.telemetry.record_search(
            SpanScope {
                trace: &search_trace,
                app_id: ask.app,
                resource_id: ask.resource,
                request_id: ask.ctx.id,
                start_unix_nano: start_ns,
            },
            ask.op.as_str(),
            provider,
            &corpus_name,
            SearchOutcome {
                hit_count: hits,
                cost_micros: None,
                error_code: err,
            },
        );
    }
    row.finish(match &result {
        Ok(Ok(_)) => "ok",
        Ok(Err(_)) => "duplicate",
        Err(e) => e.code.as_str(),
    })
    .await;
    result
}

pub(super) fn check_store_grant_count(corpus: &config::StoreCorpus, restricted: &[String]) -> ApiResult<()> {
    if corpus.visibility != config::Visibility::AllCorpus && restricted.len() > store::MAX_RESTRICTED {
        return Err(ApiError::new(Code::Unavailable).fix(
            "You hold more restricted-document grants on this corpus than a store search can send; ask an operator.",
        ));
    }
    Ok(())
}

pub(super) async fn corpus_scope(
    conn: &mut sqlx::PgConnection,
    ask: &Ask<'_>,
    corpus: &str,
) -> ApiResult<Vec<String>> {
    corpus_scope_for(conn, ask.app, ask.principal, ask.resource, corpus).await
}

/// Verify app and principal access to the corpus and return its sorted restricted-document grants.
pub(super) async fn corpus_scope_for(
    conn: &mut sqlx::PgConnection,
    app: &str,
    principal: uuid::Uuid,
    resource: &str,
    corpus: &str,
) -> ApiResult<Vec<String>> {
    let granted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM app_corpus_grants WHERE app_id = $1 AND resource_id = $3 AND corpus = $4)
            AND (EXISTS (SELECT 1 FROM user_corpus_grants WHERE principal_id = $2 AND resource_id = $3 AND corpus = $4)
                 OR EXISTS (SELECT 1 FROM group_members gm
                              JOIN group_corpus_grants gc ON gc.group_id = gm.group_id
                             WHERE gm.principal_id = $2 AND gc.resource_id = $3 AND gc.corpus = $4))",
    )
    .bind(app)
    .bind(principal)
    .bind(resource)
    .bind(corpus)
    .fetch_one(&mut *conn)
    .await?;
    if !granted {
        return Err(ApiError::new(Code::Forbidden)
            .field("/corpus")
            .fix("Ask an operator for app and user corpus grants on this corpus."));
    }
    // Match Rust's string order for the grant lookup, regardless of the database locale.
    Ok(sqlx::query_scalar(
        "SELECT document_id FROM document_grants WHERE principal_id = $1 AND resource_id = $2 AND corpus = $3 ORDER BY document_id COLLATE \"C\"",
    )
    .bind(principal)
    .bind(resource)
    .bind(corpus)
    .fetch_all(conn)
    .await?)
}

/// Check current search access and the plan's dependencies in one read snapshot.
#[allow(clippy::too_many_arguments)]
pub(super) async fn revalidate_search_access(
    db: &sqlx::PgPool,
    app: &str,
    principal: uuid::Uuid,
    resource: &str,
    op: Operation,
    revision: i32,
    corpus: &str,
    store: Option<(&str, &store::StoreWire, bool)>,
    returned_restricted: Option<&[&str]>,
) -> ApiResult<Vec<String>> {
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let snap = kernel::authz::authorize(&mut tx, principal, app, resource, op).await?;
    let changed =
        || ApiError::new(Code::Conflict).fix("The search resource or its access changed. Retry the request.");
    if snap.resource_revision != revision {
        return Err(changed());
    }
    if let Some((connection, wire, fixtures)) = store
        && store::resolve(&mut tx, connection, fixtures).await? != *wire
    {
        return Err(changed());
    }
    let live_restricted = corpus_scope_for(&mut tx, app, principal, resource, corpus).await?;
    if let Some(used_docs) = returned_restricted
        && used_docs.iter().any(|doc_id| {
            live_restricted
                .binary_search_by(|d| d.as_str().cmp(*doc_id))
                .is_err()
        })
    {
        return Err(ApiError::with_message(
            Code::Conflict,
            "Document authorization changed during search; retry the query.",
        ));
    }
    tx.commit().await?;
    Ok(live_restricted)
}

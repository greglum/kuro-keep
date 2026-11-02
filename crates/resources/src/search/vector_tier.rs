//! The vector tier of `search.query`: the middleware embeds the query (an accounted
//! `model.embed` on the corpus's embedding resource) and pgvector or a vector store ranks.

use axum::response::Response;
use kernel::{ApiError, ApiResult, Code, authz::Operation, sha256_hex};
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;

use super::{Found, Target, config, filter::Checked, pgvector, pgvector::CorpusMeta, store, view};
use crate::{
    accounting::{IdemKey, text_tokens},
    config::ModelConfig,
    embed,
    model::EmbedPurpose,
    paid::{self, Spec},
    requests::{self, Ask},
    state::State,
};

/// A search whose grants, corpus, `k` and filter terms passed.
pub(super) struct Ready {
    pub key: IdemKey,
    pub queue: OwnedSemaphorePermit,
    pub corpus: String,
    pub query: String,
    pub k: u32,
    /// The operator's fixed filter first, then the app's terms.
    pub terms: Vec<Checked>,
    /// The request's own terms, for the idempotency hash.
    pub filter_key: Vec<(String, &'static str, Vec<Value>)>,
    pub restricted: Vec<String>,
    pub target: Target,
    pub meta: CorpusMeta,
}

/// The embedding resource's revision must match what the corpus was embedded with.
fn compatible(meta: &CorpusMeta, m: &ModelConfig) -> ApiResult<()> {
    let ok = m.embed.as_ref().is_some_and(|e| {
        e.model == meta.embedding_model
            && e.version == meta.model_version
            && i64::from(e.dimensions) == i64::from(meta.dimension)
    });
    if ok {
        Ok(())
    } else {
        Err(ApiError::with_message(
            Code::UnsupportedCapability,
            "The corpus embeddings do not match the embedding resource's model, version or dimension.",
        ))
    }
}

/// The embedding a store corpus's vectors were made with. The save rules require all four on a
/// vector store (`config::check_for`).
pub(super) fn store_meta(c: &config::StoreCorpus) -> ApiResult<CorpusMeta> {
    match (
        &c.embedding_resource,
        &c.embedding_model,
        &c.model_version,
        c.dimension,
    ) {
        (Some(resource), Some(model), Some(version), Some(dimension)) => Ok(CorpusMeta {
            embedding_resource: resource.clone(),
            embedding_model: model.clone(),
            model_version: version.clone(),
            dimension: i32::try_from(dimension).unwrap_or(i32::MAX),
        }),
        _ => Err(ApiError::internal("store corpus has no embedding mapping")),
    }
}

/// Reserve and run the query embedding, then rank. `Ok(Err(response))` is an idempotent replay.
pub(super) async fn run(state: &State, ask: &Ask<'_>, r: Ready) -> ApiResult<Result<Found, Response>> {
    let limits = &state.kernel.config.limits;
    let db = &state.kernel.db;
    // The query embedding is authorized as `model.embed` for this app and user, and checked
    // against the corpus before anything is reserved.
    let spec = Spec {
        resource: &r.meta.embedding_resource,
        op: Operation::ModelEmbed,
        input_hash: sha256_hex(format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            ask.op.as_str(),
            ask.resource,
            r.corpus,
            r.k,
            json!(r.filter_key),
            r.query
        )),
        input_tokens: text_tokens([r.query.as_str()]),
        max_tokens: 0,
    };
    let route = paid::route(state, ask, &spec, |m, _| compatible(&r.meta, m)).await?;
    let mut tx = db.begin().await?;
    let paid = paid::reserve_in(&mut tx, state, ask, &r.key, spec, route, r.queue).await?;
    tx.commit().await?;
    let ticket = match paid.ticket(db, ask.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return Ok(Err(*duplicate)),
    };
    let id = ticket.request_id;
    // From here the request row is open. If this future is dropped (the client gone, or the
    // request timeout) during the embedding or the ranking, nothing else would close it; an
    // error return is closed by the embed owner or the caller.
    let mut row = requests::OpenRow::new(state, id);
    let embedded = match embed::run(state, ticket, vec![r.query.clone()], EmbedPurpose::Query, false).await {
        Ok(v) => v,
        Err(e) => {
            row.open = false;
            return Err(e);
        }
    };
    let Some(qvec) = embedded.result.vectors.first() else {
        row.open = false;
        return Err(ApiError::new(Code::UpstreamFailed));
    };
    let ranked: ApiResult<Ranked> = async {
        Ok(match &r.target {
            Target::Pgvector { pool, schema } => {
                let documents = pgvector::allowed_documents(&r.terms);
                let rank = pgvector::Rank {
                    schema,
                    corpus: &r.corpus,
                    restricted: &r.restricted,
                    documents: documents.as_deref(),
                    qvec,
                    dimension: r.meta.dimension,
                    k: r.k,
                    timeout_ms: limits.sql_timeout_ms,
                };
                (
                    pgvector::rank(pool, rank).await?,
                    "pgvector",
                    "higher_is_better",
                    false,
                )
            }
            Target::Store { wire, corpus } => {
                let plan = store::Plan {
                    corpus,
                    vector: qvec,
                    k: r.k,
                    terms: &r.terms,
                    restricted: &r.restricted,
                };
                let timeout = std::time::Duration::from_millis(limits.sql_timeout_ms);
                let secrets = &state.kernel.config.connection_secrets_dir;
                let hits = store::rank(wire, &plan, timeout, secrets).await?;
                let all = corpus.visibility == config::Visibility::AllCorpus;
                (
                    hits,
                    view::adapter(wire.protocol),
                    plan.score_order(wire.protocol),
                    all,
                )
            }
        })
    }
    .await;
    let (hits, adapter, score_order, all_corpus) = match ranked {
        Ok(v) => v,
        Err(e) => {
            row.open = false;
            return Err(e);
        }
    };
    requests::finish(db, id, "ok").await;
    row.open = false;
    Ok(Ok(Found {
        request_id: id,
        corpus: r.corpus,
        k: r.k,
        hits,
        tier: "vector",
        adapter,
        score_order,
        all_corpus,
        usage: embedded.terminal.usage(),
    }))
}

type Ranked = (Vec<super::Hit>, &'static str, &'static str, bool);

//! The vector tier of `search.query`: the middleware embeds the query (an accounted
//! `model.embed` on the corpus's embedding resource) and pgvector or a vector store ranks.

use axum::response::Response;
use kernel::{ApiError, ApiResult, Code, authz::Operation};
use tokio::sync::OwnedSemaphorePermit;

use super::{
    Found, Target, config,
    execute::{check_store_grant_count, revalidate_search_access},
    filter::Checked,
    pgvector::{self, CorpusMeta},
    store, view,
};
use crate::{
    accounting::{IdemKey, text_tokens},
    config::ModelConfig,
    embed,
    model::EmbedPurpose,
    paid::{self, Spec},
    requests::Ask,
    state::State,
};

/// A search whose grants, corpus, `k` and filter terms passed.
pub(super) struct Ready {
    pub key: IdemKey,
    pub queue: OwnedSemaphorePermit,
    pub revision: i32,
    pub corpus: String,
    pub query: String,
    pub k: u32,
    /// The operator's fixed filter first, then the app's terms.
    pub terms: Vec<Checked>,
    /// The request's idempotency input hash.
    pub input_hash: String,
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
        input_hash: r.input_hash.clone(),
        input_tokens: text_tokens([r.query.as_str()]),
        max_tokens: 0,
        idempotency_scope: None,
        failover_from: None,
        pending_hits: None,
    };
    let route = paid::route(state, ask, &spec, |m, _| compatible(&r.meta, m)).await?;
    let mut tx = db.begin().await?;
    let (paid, tpm_debit) = paid::reserve_in(&mut tx, state, ask, &r.key, spec, route, r.queue).await?;
    tx.commit().await?;
    if let Some(debit) = tpm_debit {
        debit.commit();
    }
    let ticket = match paid.ticket(state, ask.ctx.id).await {
        Ok(t) => t,
        Err(duplicate) => return Ok(Err(*duplicate)),
    };
    let id = ticket.request_id;
    // The caller's `OpenRow` closes the request row (`embed::run` leaves it open on success).
    let embedded = embed::run(state, ticket, vec![r.query.clone()], EmbedPurpose::Query, false).await?;
    let Some(qvec) = embedded.result.vectors.first() else {
        return Err(ApiError::new(Code::UpstreamFailed));
    };
    let store = match &r.target {
        Target::Pgvector { .. } => None,
        Target::Store { wire, connection, .. } => Some((
            connection.as_str(),
            wire,
            state.kernel.config.dev_fixture_providers,
        )),
    };
    let fresh_restricted = revalidate_search_access(
        db,
        ask.app,
        ask.principal,
        ask.resource,
        ask.op,
        r.revision,
        &r.corpus,
        store,
        None,
    )
    .await?;
    let (hits, adapter, score_order, all_corpus) = match &r.target {
        Target::Pgvector { pool, schema } => {
            let documents = pgvector::allowed_documents(&r.terms);
            // Refresh live document grants + generations AFTER embedding, right before ranking,
            // then revalidate ownership, primary state, grants, and generations against the exact
            // transaction that served the hits BEFORE returning results.
            let (fresh_restricted, before_gens) =
                crate::ingest::guard::snapshot_restricted_grants(db, ask.principal, ask.resource, &r.corpus)
                    .await?;
            let rank = pgvector::Rank {
                schema,
                corpus: &r.corpus,
                restricted: &fresh_restricted,
                documents: documents.as_deref(),
                qvec,
                dimension: r.meta.dimension,
                k: r.k,
                timeout_ms: limits.sql_timeout_ms,
            };
            let ranked = pgvector::rank(pool, rank).await?;
            crate::ingest::guard::verify_rank_authorization(
                db,
                ask.principal,
                ask.resource,
                schema,
                &r.corpus,
                ranked.system_identifier,
                &ranked.database,
                ranked.in_recovery,
                &ranked.restricted_doc_ids,
                &before_gens,
            )
            .await?;
            (ranked.hits, "pgvector", "higher_is_better", false)
        }
        Target::Store { wire, corpus, .. } => {
            check_store_grant_count(corpus, &fresh_restricted)?;
            let plan = store::Plan {
                corpus,
                vector: qvec,
                k: r.k,
                terms: &r.terms,
                restricted: &fresh_restricted,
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
    };
    let used_restricted = store.map(|_| super::restricted_documents(&hits));
    revalidate_search_access(
        db,
        ask.app,
        ask.principal,
        ask.resource,
        ask.op,
        r.revision,
        &r.corpus,
        store,
        used_restricted.as_deref(),
    )
    .await?;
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

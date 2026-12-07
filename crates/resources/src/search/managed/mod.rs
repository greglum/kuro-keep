//! The managed tier of `search.query`: Azure AI Search (`azure`), Amazon Bedrock Knowledge Bases
//! (`bedrock`, signed with SigV4: `sigv4`) and Vertex AI Search (`vertex`). The service owns its
//! index and ranks; the middleware sends the query text, so there is no query embedding and no
//! embedding grant. Contract: docs/SEARCH.md; wire details and sources: docs/SEARCH-MANAGED.md.
//!
//! The same rules as the vector stores: the operator's fixed filter, the app's terms and document
//! visibility go inside the service's own filter (applied in the search, before results are
//! ranked and cut to `k`), values as JSON data (Bedrock) or through a dedicated escaper (Azure
//! OData, Vertex filter strings), and every hit is checked afterwards (`hit_check::hit`).
//!
//! A managed search is paid: the resource's `micros_per_query` is reserved against the app's
//! allowance before anything is sent (the same idempotency, `max_concurrent` and `cost_limit`
//! rules as model calls) and settled once the service answers. Nothing sent releases the hold; a
//! send or status failure leaves it `unresolved` for an operator, like an ambiguous model call.
//! Once reserved, a tracked owner task dispatches and settles, so a dropped handler cannot leave
//! the hold open. A caller gone before the send releases without charge.

pub mod azure;
pub mod bedrock;
mod call;
mod sigv4;
pub mod vertex;

pub(super) use call::{Call, Failure};
use call::{PREPARE_MAX, charged, parse, prepare, read, url_with, validate_filter, with_service_source};

use std::time::Duration;

use axum::response::Response;
use kernel::{
    ApiError, ApiResult, Code,
    authz::{Operation, authorize},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    Found, Hit,
    config::{self, StoreCorpus, Visibility},
    execute::{corpus_scope, revalidate_search_access},
    filter::Checked,
    store::{self, Plan, StoreWire},
    view,
};
use crate::{
    accounting::{IdemKey, Reservation, Reserve, request_hash, reserve},
    config::VectorConfig,
    connection::Protocol,
    ledger, paid,
    requests::{self, Ask, OpenRow},
    state::State,
};

/// The most results one managed search asks for: Bedrock's `numberOfResults` and Vertex's
/// `pageSize` stop at 100.
pub const MAX_K: u32 = 100;

/// The highest per-query price a resource may set (one dollar), a guard against a typo.
const MAX_PRICE: i64 = 1_000_000;

/// Bedrock: which retrieval configuration the knowledge base takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeBase {
    /// A knowledge base on a vector store you manage: `vectorSearchConfiguration`.
    Custom,
    /// A fully managed knowledge base: `managedSearchConfiguration`.
    Managed,
}

/// Save rules for a resource on a managed connection.
pub fn check_for(c: &VectorConfig, protocol: Protocol) -> Result<(), String> {
    if !c.micros_per_query.is_some_and(|p| (0..=MAX_PRICE).contains(&p)) {
        return Err(format!(
            "a managed search resource needs micros_per_query (0-{MAX_PRICE}; 0 only for a service billed by capacity)"
        ));
    }
    for corpus in &c.corpora {
        let id = &corpus.id;
        let embedding = corpus.embedding_resource.is_some()
            || corpus.embedding_model.is_some()
            || corpus.model_version.is_some()
            || corpus.dimension.is_some();
        if embedding || corpus.metric.is_some() || corpus.tenant.is_some() || corpus.database.is_some() {
            return Err(format!(
                "corpus {id:?}: a managed service embeds and ranks itself; omit embedding_*, metric, tenant and database"
            ));
        }
        if corpus.collection.contains(':') || corpus.collection == config::PINECONE_DEFAULT {
            return Err(format!(
                "corpus {id:?}: collection is the index, knowledge base or serving config id"
            ));
        }
        if corpus.knowledge_base.is_some() && protocol != Protocol::BedrockKb {
            return Err(format!(
                "corpus {id:?}: knowledge_base applies to bedrock_kb only"
            ));
        }
        let service_text = matches!(protocol, Protocol::BedrockKb | Protocol::VertexAiSearch);
        match (service_text, corpus.fields.text.is_some()) {
            (true, true) => {
                return Err(format!(
                    "corpus {id:?}: this service returns the chunk text itself; omit fields.text"
                ));
            }
            (false, false) => return Err(format!("corpus {id:?}: fields.text is required")),
            _ => {}
        }
        if corpus.vector_field.is_some() && protocol != Protocol::AzureAiSearch {
            return Err(format!(
                "corpus {id:?}: vector_field applies to azure_ai_search only"
            ));
        }
        if protocol == Protocol::BedrockKb && !bedrock::is_kb_id(&corpus.collection) {
            return Err(format!(
                "corpus {id:?}: a Bedrock collection is the knowledge base id (10 letters or digits)"
            ));
        }
        // Vertex AI Search's references name a structured field both bare and as
        // `structData.{field}`, so Vertex also takes that one prefix (`vertex::payload`).
        let allowed = |n: &str| {
            !n.contains('.')
                || (protocol == Protocol::VertexAiSearch
                    && n.strip_prefix(vertex::STRUCT_PREFIX)
                        .is_some_and(|f| !f.contains('.')))
        };
        if !config::names(corpus).all(|n| allowed(n)) {
            return Err(format!(
                "corpus {id:?}: this service takes field names without '.' (Vertex also takes a structData. prefix)"
            ));
        }
    }
    Ok(())
}

/// A managed search whose grants, corpus, `k` and filter terms passed.
pub(super) struct Ready {
    pub key: IdemKey,
    pub queue: OwnedSemaphorePermit,
    pub revision: i32,
    /// `micros_per_query`.
    pub price: i64,
    pub query: String,
    pub k: u32,
    /// The operator's fixed filter first, then the app's terms.
    pub terms: Vec<Checked>,
    /// The request's idempotency input hash.
    pub input_hash: String,
    pub restricted: Vec<String>,
    pub wire: StoreWire,
    pub corpus: Box<StoreCorpus>,
    pub otel: crate::telemetry::record::SearchSpanCtx,
    pub auth: AuthCtx,
}

pub(super) struct AuthCtx {
    pub app: String,
    pub principal: Uuid,
    pub resource: String,
    pub op: Operation,
    pub connection: String,
}

impl Ready {
    fn plan(&self) -> Plan<'_> {
        Plan {
            corpus: &self.corpus,
            vector: &[],
            k: self.k,
            terms: &self.terms,
            restricted: &self.restricted,
        }
    }
}

/// The longest query each service takes, where its reference states one (Bedrock's
/// `KnowledgeBaseQuery.text`: 20,000 characters).
pub fn max_query_chars(protocol: Protocol) -> Option<usize> {
    (protocol == Protocol::BedrockKb).then_some(20_000)
}

/// Reserve the query's price, send it, settle. `Ok(Err(response))` is an idempotent replay.
/// `row` is the request row's guard: it covers the reservation and is handed to the owner task.
pub(super) async fn run(
    state: &State,
    ask: &Ask<'_>,
    r: Ready,
    row: &mut OpenRow,
    telemetry_owned: &mut bool,
) -> ApiResult<Result<Found, Response>> {
    let db = &state.kernel.db;
    let protocol = r.wire.protocol;
    if let Some(max) = max_query_chars(protocol)
        && r.query.chars().count() > max
    {
        return Err(ApiError::validation("query is too long for this service")
            .field("/query")
            .fix(format!("Send a query of 1-{max} characters.")));
    }
    validate_filter(protocol, &r.plan())?;
    let mut tx = db.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let reservation = Reserve {
        request_id: ask.ctx.id,
        app: ask.app,
        principal: ask.principal,
        resource: ask.resource,
        revision: r.revision,
        operation: ask.op.as_str(),
        key: &r.key,
        request_hash: request_hash(&r.key, ask.op.as_str(), &r.input_hash, ask.resource, r.revision),
        est_tokens: 0,
        pricing: None,
        est_output: 0,
        flat_cost_micros: Some(r.price),
        api_key_id: ask.api_key_id,
        key_monthly_budget_micros: ask.key_monthly_budget_micros,
        failover_from: None,
    };
    let reserved = reserve(&mut tx, reservation, &state.kernel).await?;
    // Reserve can wait for the budget lock. Read fresh grants and configuration after
    // that wait, and roll back a reservation whose access or validated plan changed.
    let snapshot = authorize(&mut tx, ask.principal, ask.app, ask.resource, ask.op).await?;
    let changed =
        || ApiError::new(Code::Conflict).fix("The search resource or its access changed. Retry the request.");
    if snapshot.resource_revision != r.revision {
        return Err(changed());
    }
    if corpus_scope(&mut tx, ask, &r.corpus.id).await? != r.restricted
        || store::resolve(
            &mut tx,
            &r.auth.connection,
            state.kernel.config.dev_fixture_providers,
        )
        .await?
            != r.wire
    {
        return Err(changed());
    }
    tx.commit().await?;
    if let Reservation::Duplicate { request_id, state: s } = reserved {
        return Ok(Err(paid::duplicate(
            db,
            &state.metrics,
            ask.ctx.id,
            request_id,
            &s,
        )
        .await));
    }
    // The reservation is committed: from here an owner task ends it, as `embed::run` does.
    let gone = CancellationToken::new();
    let _caller = gone.clone().drop_guard();
    let (otx, orx) = oneshot::channel();
    let st = state.clone();
    let id = ask.ctx.id;
    row.disarm();
    *telemetry_owned = true;
    state.tracker.spawn(async move {
        let _ = otx.send(own(st, id, r, gone).await);
    });
    orx.await
        .map_err(|_| ApiError::internal("managed search owner ended without a result"))?
        .map(Ok)
}

fn pre_dispatch_cancel(gone: &CancellationToken, shutdown: &CancellationToken) -> Option<&'static str> {
    if gone.is_cancelled() {
        Some("client_disconnect")
    } else if shutdown.is_cancelled() {
        Some(Code::Unavailable.as_str())
    } else {
        None
    }
}

async fn execute_call<T, PFut, SFut>(
    gone: &CancellationToken,
    shutdown: &CancellationToken,
    timeout: Duration,
    prepare: PFut,
    send: impl FnOnce(T) -> SFut,
) -> Result<Vec<Hit>, Failure>
where
    PFut: std::future::Future<Output = Result<T, Failure>>,
    SFut: std::future::Future<Output = Result<Vec<Hit>, Failure>>,
{
    let prepared = tokio::select! {
        biased;
        _ = gone.cancelled() => Err(Failure::ClientGone),
        _ = shutdown.cancelled() => Err(Failure::ShutdownBeforeSend),
        r = tokio::time::timeout(timeout.min(PREPARE_MAX), prepare) => match r {
            Ok(res) => res,
            Err(_) => Err(Failure::NotSent("search credentials or signing timed out")),
        }
    };
    let req = prepared?;
    if gone.is_cancelled() {
        return Err(Failure::ClientGone);
    }
    if shutdown.is_cancelled() {
        return Err(Failure::ShutdownBeforeSend);
    }

    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err(Failure::Shutdown),
        r = tokio::time::timeout(timeout, send(req)) => match r {
            Ok(o) => o,
            Err(_) => Err(Failure::Sent("managed search timed out")),
        }
    }
}

/// Release without charge if the caller disconnects or shutdown begins before send.
/// Once the call is in flight, keep reading after a disconnect so the ledger can settle.
/// If shutdown interrupts the call, record it as unresolved.
async fn own(state: State, id: Uuid, r: Ready, gone: CancellationToken) -> ApiResult<Found> {
    let db = &state.kernel.db;
    let protocol = r.wire.protocol;
    let _queue = r.queue;
    if let Some(outcome) = pre_dispatch_cancel(&gone, &state.shutdown) {
        let released = paid::release(&state, id, Code::Unavailable, outcome).await;
        r.otel
            .record_managed(&state.telemetry, None, None, Some(released.code.as_str()));
        return Err(ApiError::new(released.code));
    }
    if let Err(released) = paid::intend(&state, id).await {
        r.otel
            .record_managed(&state.telemetry, None, None, Some(released.code.as_str()));
        return Err(ApiError::new(released.code));
    }
    if let Some(outcome) = pre_dispatch_cancel(&gone, &state.shutdown) {
        let released = paid::release(&state, id, Code::Unavailable, outcome).await;
        r.otel
            .record_managed(&state.telemetry, None, None, Some(released.code.as_str()));
        return Err(ApiError::new(released.code));
    }
    let plan = Plan {
        corpus: &r.corpus,
        vector: &[],
        k: r.k,
        terms: &r.terms,
        restricted: &r.restricted,
    };
    let config = &state.kernel.config;
    let timeout = Duration::from_millis(config.limits.sql_timeout_ms);
    let call = Call {
        wire: &r.wire,
        plan: &plan,
        query: &r.query,
        timeout,
        secrets_dir: &config.connection_secrets_dir,
        fixtures: config.dev_fixture_providers,
    };
    let outcome = execute_call(&gone, &state.shutdown, timeout, prepare(&call), |req| async {
        let answer = read(req, call.plan.k).await?;
        parse(&call, &answer).map_err(Failure::Answered)
    })
    .await;
    let terminal = match &outcome {
        Ok(_) => charged(r.price),
        Err(f) => f.terminal(r.price),
    };
    let finish = ledger::finish_and_record(db, &state.metrics, id, terminal).await;
    let settled = finish.transition.as_ref().and_then(|t| t.settled.as_ref());
    if !finish.confirmed {
        r.otel
            .record_managed(&state.telemetry, None, None, Some(Code::Unavailable.as_str()));
        requests::finish(db, &state.metrics, id, Code::Unavailable.as_str()).await;
        return Err(ApiError::new(Code::Unavailable).request(id));
    }
    let hits = match outcome {
        Ok(hits) => hits,
        Err(f) => {
            let req_outcome = f.request_outcome();
            let e = f.error();
            r.otel
                .record_managed(&state.telemetry, None, settled, Some(e.code.as_str()));
            requests::finish(db, &state.metrics, id, req_outcome).await;
            return Err(e);
        }
    };
    let used_restricted = super::restricted_documents(&hits);
    if let Err(e) = revalidate_search_access(
        db,
        &r.auth.app,
        r.auth.principal,
        &r.auth.resource,
        r.auth.op,
        r.revision,
        &r.corpus.id,
        Some((&r.auth.connection, &r.wire, config.dev_fixture_providers)),
        Some(&used_restricted),
    )
    .await
    {
        r.otel
            .record_managed(&state.telemetry, None, settled, Some(e.code.as_str()));
        requests::finish(db, &state.metrics, id, e.code.as_str()).await;
        return Err(e.request(id));
    }
    r.otel
        .record_managed(&state.telemetry, Some(hits.len()), settled, None);
    requests::finish(db, &state.metrics, id, "ok").await;
    Ok(Found {
        request_id: id,
        corpus: r.corpus.id.clone(),
        k: r.k,
        hits,
        tier: "managed",
        adapter: view::adapter(protocol),
        score_order: "higher_is_better",
        all_corpus: r.corpus.visibility == Visibility::AllCorpus,
        usage: terminal.usage(),
    })
}

#[cfg(test)]
pub(crate) mod tests;

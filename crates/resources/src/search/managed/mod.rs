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

pub mod azure;
pub mod bedrock;
mod sigv4;
pub mod vertex;

use std::time::Duration;

use axum::response::Response;
use kernel::{ApiError, ApiResult, Code, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;

use super::{
    Found, Hit,
    config::{self, StoreCorpus, Visibility},
    filter::Checked,
    store::{self, Plan, StoreWire},
    view,
};
use crate::{
    accounting::{IdemKey, Reservation, Reserve, request_hash, reserve},
    config::VectorConfig,
    connection::Protocol,
    ledger::{self, Terminal},
    model::{ProviderError, auth, read_capped},
    paid,
    requests::{self, Ask},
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
    pub filter_key: Vec<(String, &'static str, Vec<Value>)>,
    pub restricted: Vec<String>,
    pub wire: StoreWire,
    pub corpus: Box<StoreCorpus>,
}

/// How a managed call ended short of hits, which decides what the ledger keeps.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// Nothing reached the service: the hold is released.
    NotSent(&'static str),
    /// The request may have arrived (a send error or a non-success status): `unresolved`.
    Sent(&'static str),
    /// The service answered, so the query is charged, but the answer failed (too large, not the
    /// expected shape, or a hit outside the filter).
    Answered(&'static str),
}

impl Failure {
    fn from_provider(e: &ProviderError, cause: &'static str) -> Self {
        if e.no_charge_proof {
            Self::NotSent(cause)
        } else {
            Self::Sent(cause)
        }
    }

    fn terminal(&self, price: i64) -> Terminal {
        match self {
            Self::NotSent(_) => Terminal::NoCharge,
            Self::Sent(_) => Terminal::Unresolved {
                reason: "upstream_failed",
                floor: crate::ledger::Floor {
                    tokens: 0,
                    cost: Some(price),
                },
            },
            Self::Answered(_) => charged(price),
        }
    }

    fn error(self) -> ApiError {
        match self {
            Self::NotSent(cause) => {
                tracing::warn!(cause, "managed search not sent");
                ApiError::new(Code::Unavailable)
                    .fix("The search service could not be reached or the request could not be built; ask an operator.")
            }
            Self::Sent(cause) | Self::Answered(cause) => store::failed(cause),
        }
    }
}

fn charged(price: i64) -> Terminal {
    Terminal::Settled {
        input: 0,
        output: 0,
        cost: Some(price),
    }
}

/// The longest query each service takes, where its reference states one (Bedrock's
/// `KnowledgeBaseQuery.text`: 20,000 characters).
pub fn max_query_chars(protocol: Protocol) -> Option<usize> {
    (protocol == Protocol::BedrockKb).then_some(20_000)
}

/// Reserve the query's price, send it, settle. `Ok(Err(response))` is an idempotent replay.
pub(super) async fn run(state: &State, ask: &Ask<'_>, r: Ready) -> ApiResult<Result<Found, Response>> {
    let db = &state.kernel.db;
    let protocol = r.wire.protocol;
    if let Some(max) = max_query_chars(protocol)
        && r.query.chars().count() > max
    {
        return Err(ApiError::validation("query is too long for this service")
            .field("/query")
            .fix(format!("Send a query of 1-{max} characters.")));
    }
    let input_hash = sha256_hex(format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        ask.op.as_str(),
        ask.resource,
        r.corpus.id,
        r.k,
        json!(r.filter_key),
        r.query
    ));
    let mut tx = db.begin().await?;
    let reservation = Reserve {
        request_id: ask.ctx.id,
        app: ask.app,
        principal: ask.principal,
        resource: ask.resource,
        revision: r.revision,
        operation: ask.op.as_str(),
        key: &r.key,
        request_hash: request_hash(&r.key, ask.op.as_str(), &input_hash, ask.resource, r.revision),
        est_tokens: 0,
        pricing: None,
        est_output: 0,
        flat_cost_micros: Some(r.price),
    };
    let reserved = reserve(&mut tx, reservation, &state.kernel).await?;
    tx.commit().await?;
    if let Reservation::Duplicate { request_id, state: s } = reserved {
        return Ok(Err(paid::duplicate(db, ask.ctx.id, request_id, &s).await));
    }
    let id = ask.ctx.id;
    let _queue = r.queue;
    if !ledger::mark_dispatched(db, id).await? {
        let _ = ledger::finish(db, id, Terminal::NoCharge).await;
        return Err(ApiError::new(Code::Conflict));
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
    // Credentials, signing and the request are prepared first, under their own deadline;
    // nothing has been sent if that fails or times out, so the hold is released. Then a total
    // deadline on the send and the answer, like the vector stores: a service that trickles its
    // answer cannot hold the search past `sql_timeout_ms`.
    let outcome = match tokio::time::timeout(timeout.min(PREPARE_MAX), prepare(&call)).await {
        Err(_) => Err(Failure::NotSent("search credentials or signing timed out")),
        Ok(Err(f)) => Err(f),
        Ok(Ok(req)) => {
            let sent = async {
                let answer = read(req, call.plan.k).await?;
                parse(&call, &answer).map_err(Failure::Answered)
            };
            match tokio::time::timeout(timeout, sent).await {
                Ok(o) => o,
                Err(_) => Err(Failure::Sent("managed search timed out")),
            }
        }
    };
    let terminal = match &outcome {
        Ok(_) => charged(r.price),
        Err(f) => f.terminal(r.price),
    };
    if !ledger::finish(db, id, terminal).await.unwrap_or(false) {
        tracing::error!(request_id = %id, "could not record the managed search's terminal state");
    }
    let hits = outcome.map_err(Failure::error)?;
    requests::finish(db, id, "ok").await;
    Ok(Ok(Found {
        request_id: id,
        corpus: r.corpus.id.clone(),
        k: r.k,
        hits,
        tier: "managed",
        adapter: view::adapter(protocol),
        score_order: "higher_is_better",
        all_corpus: r.corpus.visibility == Visibility::AllCorpus,
        usage: terminal.usage(),
    }))
}

/// One managed call as an adapter sees it.
pub(super) struct Call<'a> {
    pub wire: &'a StoreWire,
    pub plan: &'a Plan<'a>,
    pub query: &'a str,
    pub timeout: Duration,
    pub secrets_dir: &'a std::path::Path,
    /// `dev_fixture_providers`: Bedrock signs with fixture credentials for a loopback base URL.
    pub fixtures: bool,
}

/// The longest credential fetch, secret read and signing step allowed before the send.
const PREPARE_MAX: Duration = Duration::from_secs(10);

/// The request, ready to send: nothing has reached the service, so any failure is `NotSent`.
async fn prepare(c: &Call<'_>) -> Result<reqwest::RequestBuilder, Failure> {
    match c.wire.protocol {
        Protocol::AzureAiSearch => {
            let (url, body) = azure::request(c).map_err(Failure::NotSent)?;
            with_header(c, &url, &body).await
        }
        Protocol::VertexAiSearch => {
            let (url, body) = vertex::request(c).map_err(Failure::NotSent)?;
            with_header(c, &url, &body).await
        }
        Protocol::BedrockKb => bedrock::prepare(c).await,
        _ => Err(Failure::NotSent("not a managed search protocol")),
    }
}

fn parse(c: &Call<'_>, answer: &Value) -> Result<Vec<Hit>, &'static str> {
    match c.wire.protocol {
        Protocol::AzureAiSearch => azure::hits(answer, c.plan),
        Protocol::VertexAiSearch => vertex::hits(answer, c.plan),
        _ => bedrock::hits(answer, c.plan),
    }
}

/// A `POST` with the connection's credential header (Azure, Vertex).
async fn with_header(c: &Call<'_>, url: &url::Url, body: &Value) -> Result<reqwest::RequestBuilder, Failure> {
    let (http, header) = auth::connect(&c.wire.auth, c.wire.reach, c.timeout, c.secrets_dir)
        .await
        .map_err(|_| Failure::NotSent("search credential unavailable"))?;
    Ok(auth::post(&http, url.as_str(), header.as_ref(), body)
        .map_err(|_| Failure::NotSent("search request not built"))?
        .timeout(c.timeout))
}

/// Send, refuse a non-success status (its body is never read: it can echo the query), and read
/// a capped JSON answer.
async fn read(req: reqwest::RequestBuilder, k: u32) -> Result<Value, Failure> {
    let resp = auth::send(req)
        .await
        .map_err(|e| Failure::from_provider(&e, "search request failed or was refused"))?;
    let bytes = read_capped(resp, store::answer_cap(k))
        .await
        .map_err(|_| Failure::Answered("search answer failed or was too large"))?;
    serde_json::from_slice(&bytes).map_err(|_| Failure::Answered("search answer is not JSON"))
}

/// The connection's base URL with `segments` appended.
fn url_with(base: &str, segments: &[&str]) -> Result<url::Url, &'static str> {
    let mut url = url::Url::parse(base).map_err(|_| "search base_url is invalid")?;
    url.path_segments_mut()
        .map_err(|()| "search base_url cannot take a path")?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

/// A hit's title and source from the service's own document record, when the corpus maps none.
fn with_service_source(mut h: Hit, title: Option<&Value>, source: Option<&Value>) -> Hit {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
    h.title = h.title.or_else(|| text(title));
    h.source = h.source.or_else(|| text(source));
    h
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::search::store::tests::corpus;

    /// The store test corpus without the vector-store fields.
    pub fn managed_corpus(collection: &str) -> StoreCorpus {
        let mut c = corpus(collection);
        c.vector_field = None;
        c.embedding_resource = None;
        c.embedding_model = None;
        c.model_version = None;
        c.dimension = None;
        c
    }

    /// A call on a fresh wire to `base` (leaked: tests only).
    pub(in crate::search) fn call<'a>(protocol: Protocol, base: &str, plan: &'a Plan<'a>) -> Call<'a> {
        let wire = Box::leak(Box::new(StoreWire {
            protocol,
            base_url: base.to_owned(),
            auth: crate::connection::Auth::default(),
            reach: crate::egress::Reach {
                allow_private: false,
                private_only: false,
            },
            api_version: None,
            region: Some("us-west-2".into()),
        }));
        Call {
            wire,
            plan,
            query: "visitor hours",
            timeout: Duration::from_secs(1),
            secrets_dir: std::path::Path::new("/nonexistent"),
            fixtures: false,
        }
    }

    #[test]
    fn managed_mappings_take_no_embedding_and_need_a_price() {
        let mut c = corpus("handbook");
        c.vector_field = None;
        let cfg = |c: &StoreCorpus, price: Option<i64>| VectorConfig {
            database_url: None,
            schema: None,
            connection: Some("search".into()),
            micros_per_query: price,
            corpora: vec![c.clone()],
            max_matches: None,
        };
        assert!(
            check_for(&cfg(&c, Some(2_000)), Protocol::AzureAiSearch).is_err(),
            "embedding"
        );
        for f in [
            &mut c.embedding_resource,
            &mut c.embedding_model,
            &mut c.model_version,
        ] {
            *f = None;
        }
        c.dimension = None;
        check_for(&cfg(&c, Some(2_000)), Protocol::AzureAiSearch).expect("azure");
        assert!(
            check_for(&cfg(&c, None), Protocol::AzureAiSearch).is_err(),
            "price"
        );
        assert!(check_for(&cfg(&c, Some(-1)), Protocol::AzureAiSearch).is_err());
        assert!(
            check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).is_err(),
            "fields.text"
        );
        c.fields.text = None;
        check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).expect("vertex");
        assert!(
            check_for(&cfg(&c, Some(0)), Protocol::BedrockKb).is_err(),
            "kb id"
        );
        c.metadata[0].name = "structData.year".into();
        check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).expect("vertex takes structData.");
        c.metadata[0].name = "other.year".into();
        assert!(
            check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).is_err(),
            "only structData."
        );
        c.metadata[0].name = "structData.year".into();
        assert!(
            check_for(&cfg(&c, Some(0)), Protocol::AzureAiSearch).is_err(),
            "vertex only"
        );
        c.metadata[0].name = "year".into();
        c.collection = "KB12345678".into();
        check_for(&cfg(&c, Some(0)), Protocol::BedrockKb).expect("bedrock");
    }

    #[test]
    fn failures_decide_what_the_ledger_keeps() {
        assert_eq!(Failure::NotSent("x").terminal(5), Terminal::NoCharge);
        assert_eq!(Failure::Answered("x").terminal(5), charged(5));
        assert_eq!(Failure::Sent("x").terminal(5).state(), "unresolved");
    }
}

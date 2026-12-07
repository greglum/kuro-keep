//! One managed call: the request each service takes, prepared (credentials, signing) and sent
//! under its deadlines, and its answer read and parsed into hits.

use std::time::Duration;

use kernel::{ApiError, ApiResult, Code};
use serde_json::Value;

use super::{azure, bedrock, vertex};
use crate::{
    connection::Protocol,
    ledger::{self, Terminal},
    model::{ProviderError, auth, read_capped},
    search::{
        Hit,
        store::{self, Plan, StoreWire},
    },
};

/// Validate protocol-specific filter encoding before opening a reservation transaction.
pub(super) fn validate_filter(protocol: Protocol, plan: &Plan<'_>) -> ApiResult<()> {
    let res = match protocol {
        Protocol::AzureAiSearch => azure::filter(plan).map(|_| ()),
        Protocol::VertexAiSearch => vertex::filter(plan).map(|_| ()),
        Protocol::BedrockKb
        | Protocol::OpenaiCompatible
        | Protocol::Bedrock
        | Protocol::Anthropic
        | Protocol::Gemini
        | Protocol::Cohere
        | Protocol::Qdrant
        | Protocol::Opensearch
        | Protocol::Elasticsearch
        | Protocol::Chroma
        | Protocol::Weaviate
        | Protocol::Milvus
        | Protocol::Pinecone
        | Protocol::Redis => Ok(()),
    };
    res.map_err(|msg| {
        ApiError::validation(msg)
            .field("/filter")
            .fix("Adjust the search filter values for this managed search provider.")
    })
}

/// How a managed call ended short of hits, which decides what the ledger keeps.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::search) enum Failure {
    /// The caller disconnected before the send began.
    ClientGone,
    /// The server started shutting down before the send began.
    ShutdownBeforeSend,
    /// Shutdown interrupted an in-flight call that may still be billed.
    Shutdown,
    /// Nothing reached the service: the hold is released.
    NotSent(&'static str),
    /// The request may have arrived (a send error or a non-success status): `unresolved`.
    Sent(&'static str),
    /// The service answered, so the query is charged, but the answer failed (too large, not the
    /// expected shape, or a hit outside the filter).
    Answered(&'static str),
}

impl Failure {
    pub(super) fn from_provider(e: &ProviderError, cause: &'static str) -> Self {
        if e.no_charge_proof {
            Self::NotSent(cause)
        } else {
            Self::Sent(cause)
        }
    }

    pub(super) fn terminal(&self, price: i64) -> Terminal {
        match self {
            Self::ClientGone | Self::ShutdownBeforeSend | Self::NotSent(_) => Terminal::NoCharge,
            Self::Shutdown => Terminal::Unresolved {
                reason: "shutdown",
                floor: ledger::Floor {
                    tokens: 0,
                    cost: Some(price),
                },
            },
            Self::Sent(_) => Terminal::Unresolved {
                reason: "upstream_failed",
                floor: ledger::Floor {
                    tokens: 0,
                    cost: Some(price),
                },
            },
            Self::Answered(_) => charged(price),
        }
    }

    pub(super) fn error(self) -> ApiError {
        match self {
            Self::ClientGone | Self::ShutdownBeforeSend | Self::Shutdown => ApiError::new(Code::Unavailable),
            Self::NotSent(cause) => {
                tracing::warn!(cause, "managed search not sent");
                ApiError::new(Code::Unavailable)
                    .fix("The search service could not be reached or the request could not be built; ask an operator.")
            }
            Self::Sent(cause) | Self::Answered(cause) => store::failed(cause),
        }
    }

    pub(super) fn request_outcome(&self) -> &'static str {
        match self {
            Self::ClientGone => "client_disconnect",
            Self::ShutdownBeforeSend | Self::NotSent(_) | Self::Shutdown => Code::Unavailable.as_str(),
            Self::Sent(_) | Self::Answered(_) => Code::UpstreamFailed.as_str(),
        }
    }
}

pub(super) fn charged(price: i64) -> Terminal {
    Terminal::Settled {
        input: 0,
        output: 0,
        cost: Some(price),
    }
}

/// One managed call as an adapter sees it.
pub(in crate::search) struct Call<'a> {
    pub wire: &'a StoreWire,
    pub plan: &'a Plan<'a>,
    pub query: &'a str,
    pub timeout: Duration,
    pub secrets_dir: &'a std::path::Path,
    /// `dev_fixture_providers`: Bedrock signs with fixture credentials for a loopback base URL.
    pub fixtures: bool,
}

/// The longest credential fetch, secret read and signing step allowed before the send.
pub(super) const PREPARE_MAX: Duration = Duration::from_secs(10);

/// The request, ready to send: nothing has reached the service, so any failure is `NotSent`.
pub(super) async fn prepare(c: &Call<'_>) -> Result<reqwest::RequestBuilder, Failure> {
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

pub(super) fn parse(c: &Call<'_>, answer: &Value) -> Result<Vec<Hit>, &'static str> {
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
    auth::post(&http, url.as_str(), header.as_ref(), body)
        .map_err(|_| Failure::NotSent("search request not built"))
}

/// Send, refuse a non-success status (its body is never read: it can echo the query), and read
/// a capped JSON answer.
pub(super) async fn read(req: reqwest::RequestBuilder, k: u32) -> Result<Value, Failure> {
    let resp = auth::send(req)
        .await
        .map_err(|e| Failure::from_provider(&e, "search request failed or was refused"))?;
    let bytes = read_capped(resp, store::answer_cap(k))
        .await
        .map_err(|_| Failure::Answered("search answer failed or was too large"))?;
    serde_json::from_slice(&bytes).map_err(|_| Failure::Answered("search answer is not JSON"))
}

/// The connection's base URL with `segments` appended.
pub(super) fn url_with(base: &str, segments: &[&str]) -> Result<url::Url, &'static str> {
    let mut url = url::Url::parse(base).map_err(|_| "search base_url is invalid")?;
    url.path_segments_mut()
        .map_err(|()| "search base_url cannot take a path")?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

/// A hit's title and source from the service's own document record, when the corpus maps none.
pub(super) fn with_service_source(mut h: Hit, title: Option<&Value>, source: Option<&Value>) -> Hit {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
    h.title = h.title.or_else(|| text(title));
    h.source = h.source.or_else(|| text(source));
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_decide_what_the_ledger_keeps() {
        let unresolved = |reason| Terminal::Unresolved {
            reason,
            floor: ledger::Floor {
                tokens: 0,
                cost: Some(5),
            },
        };
        for (failure, terminal, outcome, code) in [
            (
                Failure::ClientGone,
                Terminal::NoCharge,
                "client_disconnect",
                Code::Unavailable,
            ),
            (
                Failure::ShutdownBeforeSend,
                Terminal::NoCharge,
                "unavailable",
                Code::Unavailable,
            ),
            (
                Failure::Shutdown,
                unresolved("shutdown"),
                "unavailable",
                Code::Unavailable,
            ),
            (
                Failure::NotSent("x"),
                Terminal::NoCharge,
                "unavailable",
                Code::Unavailable,
            ),
            (
                Failure::Sent("x"),
                unresolved("upstream_failed"),
                "upstream_failed",
                Code::UpstreamFailed,
            ),
            (
                Failure::Answered("x"),
                charged(5),
                "upstream_failed",
                Code::UpstreamFailed,
            ),
        ] {
            assert_eq!(failure.terminal(5), terminal, "{failure:?}");
            assert_eq!(failure.request_outcome(), outcome, "{failure:?}");
            assert_eq!(failure.error().code, code);
        }
    }
}

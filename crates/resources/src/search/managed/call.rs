//! One managed call: the request each service takes, prepared (credentials, signing) and sent
//! under its deadlines, and its answer read and parsed into hits.

use std::time::Duration;

use serde_json::Value;

use super::{Failure, azure, bedrock, vertex};
use crate::{
    connection::Protocol,
    model::{auth, read_capped},
    search::{
        Hit,
        store::{self, Plan, StoreWire},
    },
};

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
    Ok(auth::post(&http, url.as_str(), header.as_ref(), body)
        .map_err(|_| Failure::NotSent("search request not built"))?
        .timeout(c.timeout))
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

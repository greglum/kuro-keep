//! The Streamable HTTP exchange with one upstream. Discovery first sends `server/discover` at
//! MCP `2026-07-28` and classifies the answer (`negotiate`). A modern upstream is then asked for
//! `tools/list` with per-request `_meta` and mirrored headers and no session. A legacy one gets
//! `initialize`, the `initialized` notification, then `tools/list` until it gives no cursor.
//! A proxied `tools/call` is sent once the caller has checked again that it may still send it
//! (`crate::mcp::upstream_call`): as one modern request when sync last saw a modern upstream,
//! and otherwise, or when that request is refused as one the upstream does not speak, after the
//! legacy handshake. Every request is a `POST` to the
//! registered URL over the egress-pinned provider client (no redirects, retries or proxy). There
//! is no `GET` stream, no resumption and no legacy HTTP+SSE fallback, whose endpoint the upstream
//! chooses. The client offers no capabilities, so requests the upstream sends back are not answered.

use std::{collections::HashSet, path::Path, time::Duration};

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{
    Failure,
    answer::{self, Tool},
    negotiate::{self, Called, Era, HEADER_METHOD, MODERN},
};
use crate::{
    egress::Reach,
    mcp::{HEADER_NAME, HEADER_PROTOCOL, PROTOCOL_VERSION, encode_name},
    mcp_upstreams::Settings,
    model::{AuthHeader, auth, read_capped},
};

/// The legacy revision offered: the one docs/ROADMAP.md targets for upstream servers. An upstream
/// may answer an earlier Streamable HTTP revision; `initialize` and `tools/list` are the same in all.
const REVISION: &str = "2025-11-25";
/// Legacy revisions accepted, most preferred first.
const REVISIONS: [&str; 3] = [REVISION, "2025-06-18", PROTOCOL_VERSION];

const HEADER_SESSION: &str = "mcp-session-id";
const MAX_SESSION_BYTES: usize = 1024;
/// Bytes read from the upstream in one discovery, over all its answers.
pub(super) const MAX_BYTES: usize = 1 << 20;
/// Tools in one discovery: the largest page an operator list gives (`kernel::page_limit`).
pub(super) const MAX_TOOLS: usize = 200;
pub(super) const MAX_PAGES: usize = 20;
const MAX_CURSOR_BYTES: usize = 1024;

#[derive(Debug)]
pub(crate) struct Found {
    pub revision: &'static str,
    pub pages: usize,
    pub tools: Vec<Tool>,
}

/// The answer to a modern `tools/call`.
pub(crate) enum ModernCall {
    /// The upstream's complete result, which is untrusted.
    Answered(Value),
    /// Refused as a request the upstream does not speak; nothing ran. [`Upstream::initialize`]
    /// with this revision, [`Upstream::initialized`], then [`Upstream::call_tool`], is the one
    /// fallback, with the caller's checks before each.
    Legacy(&'static str),
}

/// One exchange with the endpoint and credential it was connected with.
pub(crate) struct Upstream {
    http: reqwest::Client,
    credential: Option<AuthHeader>,
    url: String,
    /// Set once the upstream has agreed to it.
    revision: Option<&'static str>,
    /// Requests carry modern `_meta` and headers: while probing, and after a modern answer.
    modern: bool,
    /// A legacy session, kept for this exchange only. Never set in modern mode.
    session: Option<HeaderValue>,
    bytes_left: usize,
    last_id: u64,
}

impl Upstream {
    /// Read the credential and build the client for settings that were just validated. Sends nothing.
    pub async fn new(settings: &Settings, secrets_dir: &Path, limit: Duration) -> Result<Self, Failure> {
        let reach = Reach {
            allow_private: settings.allow_private_network,
            ..Reach::default()
        };
        let (http, credential) = auth::connect(&settings.auth, reach, limit, secrets_dir)
            .await
            .map_err(|_| Failure::Credential)?;
        Ok(Self {
            http,
            credential,
            url: settings.endpoint_url.clone(),
            revision: None,
            modern: false,
            session: None,
            bytes_left: MAX_BYTES,
            last_id: 0,
        })
    }

    /// `deadline` covers the whole exchange, probe and fallback included, so an upstream that
    /// trickles its answers cannot hold it longer.
    pub async fn discover(self, deadline: Instant) -> Result<Found, Failure> {
        tokio::time::timeout_at(deadline, self.exchange())
            .await
            .unwrap_or(Err(Failure::Timeout))
    }

    /// One `tools/call`, sent only after [`Self::initialize`], [`Self::initialized`] and the
    /// caller's own checks; the
    /// caller bounds both with one deadline. The result is the upstream's and untrusted; an answer
    /// that repeats the credential is refused, like a tool list that does.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, Failure> {
        if self.revision.is_none() {
            return Err(Failure::NotConnected);
        }
        let params = json!({ "name": name, "arguments": arguments });
        let (_, result) = self.call("tools/call", params).await?;
        self.unechoed(result)
    }

    /// One `tools/call` at [`MODERN`], with per-request `_meta`, mirrored headers, no handshake and
    /// no session; the caller's own checks come first. Only a status that can say which era the
    /// upstream speaks has its body read, and only a version refusal to this very request leads
    /// to [`ModernCall::Legacy`] (`negotiate::called`). The caller checks again before it sends
    /// anything more.
    pub async fn call_tool_modern(&mut self, name: &str, arguments: Value) -> Result<ModernCall, Failure> {
        self.modern = true;
        let id = self.next_id();
        let params = json!({ "name": name, "arguments": arguments, "_meta": negotiate::meta() });
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
        let resp = self.send(&body).await?;
        let status = resp.status().as_u16();
        if !negotiate::readable(status) {
            return Err(Failure::Http);
        }
        let (media, bytes) = self.read(resp).await?;
        match negotiate::called(status, media.as_deref(), &bytes, id, &REVISIONS)? {
            Called::Result(result) => self.unechoed(result).map(ModernCall::Answered),
            Called::Legacy(offer) => Ok(ModernCall::Legacy(offer)),
        }
    }

    /// `result`, unless it repeats the credential.
    fn unechoed(&self, result: Value) -> Result<Value, Failure> {
        if let Some((_, value)) = &self.credential
            && answer::mentions(&result, value)
        {
            return Err(Failure::CredentialEcho);
        }
        Ok(result)
    }

    async fn exchange(mut self) -> Result<Found, Failure> {
        let revision = match self.probe().await? {
            Era::Modern => MODERN,
            Era::Legacy(offer) => self.handshake(offer).await?,
        };
        let (pages, tools) = self.list().await?;
        if let Some((_, value)) = &self.credential
            && answer::mentions(&tools, value)
        {
            return Err(Failure::CredentialEcho);
        }
        Ok(Found {
            revision,
            pages,
            tools,
        })
    }

    /// `server/discover` at [`MODERN`], classified before any fallback. Only a status that can
    /// say which era the upstream speaks (200, 400 or 404) has its body read, within the byte limit.
    async fn probe(&mut self) -> Result<Era, Failure> {
        self.modern = true;
        let id = self.next_id();
        let params = json!({ "_meta": negotiate::meta() });
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": "server/discover", "params": params });
        let resp = self.send(&body).await?;
        let status = resp.status().as_u16();
        if !negotiate::readable(status) {
            return Err(Failure::Http);
        }
        let (media, bytes) = self.read(resp).await?;
        let era = negotiate::classify(status, media.as_deref(), &bytes, id, &REVISIONS);
        self.modern = matches!(era, Ok(Era::Modern));
        if self.modern {
            self.revision = Some(MODERN);
        }
        era
    }

    /// `initialize` offering `offer`, and the `initialized` notification. Sends no tool call.
    async fn handshake(&mut self, offer: &'static str) -> Result<&'static str, Failure> {
        let revision = self.initialize(Some(offer)).await?;
        self.initialized().await?;
        Ok(revision)
    }

    /// `initialize` offering `offer`, or [`REVISION`] when `None`, and nothing more: the caller
    /// checks that it may go on before [`Self::initialized`].
    pub async fn initialize(&mut self, offer: Option<&'static str>) -> Result<&'static str, Failure> {
        self.modern = false;
        let params = json!({
            "protocolVersion": offer.unwrap_or(REVISION),
            "capabilities": {},
            "clientInfo": { "name": "kurokeep", "version": env!("CARGO_PKG_VERSION") },
        });
        let (headers, result) = self.call("initialize", params).await?;
        let revision = REVISIONS
            .into_iter()
            .find(|r| result["protocolVersion"] == *r)
            .ok_or(Failure::Revision)?;
        if !result["capabilities"]["tools"].is_object() {
            return Err(Failure::Revision);
        }
        self.revision = Some(revision);
        self.session = session_id(&headers)?;
        Ok(revision)
    }

    /// The `initialized` notification that ends the handshake. Answered `202` without a body,
    /// which is never read.
    pub async fn initialized(&mut self) -> Result<(), Failure> {
        if self.revision.is_none() || self.modern {
            return Err(Failure::NotConnected);
        }
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        self.post(&note).await?;
        Ok(())
    }

    async fn list(&mut self) -> Result<(usize, Vec<Tool>), Failure> {
        let mut tools = Vec::new();
        let mut names = HashSet::new();
        let mut cursors = HashSet::new();
        let mut params = json!({});
        for page in 1..=MAX_PAGES {
            let (_, result) = self.call("tools/list", params).await?;
            negotiate::complete(&result, !self.modern)?;
            let listed = result["tools"].as_array().ok_or(Failure::Malformed)?;
            if tools.len() + listed.len() > MAX_TOOLS {
                return Err(Failure::Limit);
            }
            for raw in listed {
                let tool = Tool::read(raw)?;
                if !names.insert(tool.name.clone()) {
                    return Err(Failure::Tool);
                }
                tools.push(tool);
            }
            let cursor = match &result["nextCursor"] {
                Value::Null => return Ok((page, tools)),
                Value::String(c) if (1..=MAX_CURSOR_BYTES).contains(&c.len()) => c,
                _ => return Err(Failure::Cursor),
            };
            if !cursors.insert(cursor.clone()) {
                return Err(Failure::Cursor);
            }
            params = json!({ "cursor": cursor });
        }
        Err(Failure::Limit)
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// One JSON-RPC request, and the result in the answer that carries its id. In modern mode the
    /// params carry the per-request `_meta`.
    async fn call(&mut self, method: &str, mut params: Value) -> Result<(HeaderMap, Value), Failure> {
        let id = self.next_id();
        if self.modern {
            params["_meta"] = negotiate::meta();
        }
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let resp = self.post(&body).await?;
        let headers = resp.headers().clone();
        let (media, bytes) = self.read(resp).await?;
        let result = match media.as_deref() {
            Some("application/json") => answer::json(&bytes, id)?,
            Some("text/event-stream") => answer::event_stream(&bytes, id)?,
            _ => return Err(Failure::Malformed),
        };
        Ok((headers, result))
    }

    /// The media type and body of an answer, charged to the one byte limit of this exchange. A
    /// missing, repeated or comma-joined `Content-Type` has no media type, so the answer is refused
    /// rather than read by whichever value comes first.
    async fn read(&mut self, resp: reqwest::Response) -> Result<(Option<String>, Vec<u8>), Failure> {
        let mut types = resp.headers().get_all(CONTENT_TYPE).iter();
        let media = match (types.next(), types.next()) {
            (Some(only), None) => only
                .to_str()
                .ok()
                .filter(|v| !v.contains(','))
                .and_then(|v| v.split(';').next())
                .map(|v| v.trim().to_ascii_lowercase()),
            _ => None,
        };
        let bytes = read_capped(resp, self.bytes_left)
            .await
            .map_err(|_| Failure::Unreadable)?;
        self.bytes_left -= bytes.len();
        Ok((media, bytes))
    }

    /// Send, and refuse any status other than success.
    async fn post(&self, body: &Value) -> Result<reqwest::Response, Failure> {
        let resp = self.send(body).await?;
        if !resp.status().is_success() {
            return Err(Failure::Http);
        }
        Ok(resp)
    }

    /// Send with the headers of the current mode: in modern mode the revision, `Mcp-Method` and,
    /// for `tools/call`, `Mcp-Name` mirrored from the body, and never a session; in legacy mode the
    /// agreed revision and session.
    async fn send(&self, body: &Value) -> Result<reqwest::Response, Failure> {
        let mut req = auth::post(&self.http, &self.url, self.credential.as_ref(), body)
            .map_err(|_| Failure::NotConnected)?
            .header(ACCEPT, "application/json, text/event-stream");
        if self.modern {
            let method = body["method"].as_str().unwrap_or_default();
            req = req.header(HEADER_PROTOCOL, MODERN).header(HEADER_METHOD, method);
            if method == "tools/call" {
                let name = body["params"]["name"].as_str().unwrap_or_default();
                req = req.header(HEADER_NAME, encode_name(name));
            }
        } else {
            if let Some(revision) = self.revision {
                req = req.header(HEADER_PROTOCOL, revision);
            }
            if let Some(session) = &self.session {
                req = req.header(HEADER_SESSION, session.clone());
            }
        }
        auth::send_any(req).await.map_err(|e| match e.no_charge_proof {
            true => Failure::NotConnected,
            false => Failure::Http,
        })
    }
}

/// The session id to send back, if the upstream gave one: one bounded header of visible ASCII.
fn session_id(headers: &HeaderMap) -> Result<Option<HeaderValue>, Failure> {
    let mut ids = headers.get_all(HEADER_SESSION).iter();
    let Some(id) = ids.next() else {
        return Ok(None);
    };
    let visible = id.as_bytes().iter().all(u8::is_ascii_graphic);
    if ids.next().is_some() || !visible || !(1..=MAX_SESSION_BYTES).contains(&id.len()) {
        return Err(Failure::Malformed);
    }
    let mut id = id.clone();
    id.set_sensitive(true);
    Ok(Some(id))
}

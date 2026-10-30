//! Serving on an app origin, in the order docs/ARCHITECTURE.md fixes: platform paths, pinned
//! `/_r/<release>/` files, then the active release's manifest routing. Protected apps need an
//! app session with user-app access for every file; every public-app byte passes the egress guard.

use axum::{
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use kernel::{
    Code,
    authz::has_app_access,
    context::{RequestCtx, Session, SessionKind},
};

use crate::{
    Shared, db,
    files::{self, FileRef, Planned, plain},
    headers,
    manifest::Manifest,
    routing::{self, Route},
};

pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Open one manifest file of a release. The disk path comes from the manifest key, never from
/// the request, so a path outside the release cannot be named.
pub async fn serve_key(
    st: &Shared,
    method: &Method,
    req: &HeaderMap,
    m: &Manifest,
    key: &str,
    cache_control: Option<&str>,
) -> Option<Planned> {
    let entry = m.files.get(key)?;
    let f = FileRef {
        disk: db::release_dir(&st.kernel, &m.app, &m.release).join(key),
        etag: format!("\"{}\"", entry.sha256),
        size: entry.size,
        content_type: files::content_type(key),
    };
    let cache = match cache_control {
        Some(c) => c,
        None if files::is_html(&f.content_type) => "no-cache",
        None => m.cache_for(key).unwrap_or("no-cache"),
    };
    Some(files::respond(method, req, &f, cache).await)
}

fn is_document(method: &Method, req: &HeaderMap) -> bool {
    let header = |n: &str| req.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    method == Method::GET
        && (header("sec-fetch-dest") == "document" || header(header::ACCEPT.as_str()).contains("text/html"))
}

/// `Some(response)` when the request may not read this protected app's files.
async fn protected_gate(
    st: &Shared,
    ctx: &RequestCtx,
    app: &str,
    session: Option<&Session>,
    parts: &Parts,
) -> Option<Response> {
    let session = session.filter(|s| s.kind == SessionKind::App && s.app_id.as_deref() == Some(app));
    let Some(session) = session else {
        if is_document(&parts.method, &parts.headers) {
            let target = parts.uri.path_and_query().map_or("/", |p| p.as_str());
            let encoded: String = url::form_urlencoded::byte_serialize(target.as_bytes()).collect();
            return Some(Redirect::to(&format!("/_mw/auth/login?return_to={encoded}")).into_response());
        }
        return Some(ctx.err(Code::Unauthenticated).into_response());
    };
    let allowed = match st.kernel.db.acquire().await {
        Ok(mut conn) => has_app_access(&mut conn, session.principal.id, app).await,
        Err(e) => Err(e.into()),
    };
    match allowed {
        Ok(true) => None,
        Ok(false) => Some(ctx.err(Code::Forbidden).into_response()),
        Err(e) => Some(e.into_response()),
    }
}

pub fn is_platform(path: &str) -> bool {
    path == "/_mw" || path.starts_with("/_mw/")
}

/// Split `/_r/<release>/<key>`.
pub fn pinned(path: &str) -> Option<(&str, &str)> {
    path.strip_prefix("/_r/")?.split_once('/')
}

pub async fn serve(st: &Shared, ctx: &RequestCtx, session: Option<Session>, parts: &Parts) -> Response {
    let Some(app) = ctx.app_id() else {
        return ctx.err(Code::AppContextMismatch).into_response();
    };
    let raw = parts.uri.path();
    let decoded = files::decode_path(raw);
    // Check both forms so `/%5Fmw/...` cannot reach the SPA.
    if [Some(raw), decoded.as_deref()]
        .into_iter()
        .flatten()
        .any(is_platform)
    {
        return ctx.err(Code::NotFound).into_response();
    }
    let pin = decoded.as_deref().and_then(pinned);
    let row = match db::app_row(&st.kernel, app, pin.map(|p| p.0)).await {
        Ok(Some(row)) if row.enabled => row,
        Ok(_) => return plain(StatusCode::NOT_FOUND, "Not found."),
        Err(e) => return e.into_response(),
    };
    let mut response = if row.protected
        && let Some(denied) = protected_gate(st, ctx, app, session.as_ref(), parts).await
    {
        denied
    } else {
        // Every public-app byte counts toward the egress budget, signed in or not.
        route(st, ctx, parts, app, &row, decoded.as_deref(), !row.protected).await
    };
    headers::apply_policy(response.headers_mut(), &row.header_policy);
    response
}

async fn route(
    st: &Shared,
    ctx: &RequestCtx,
    parts: &Parts,
    app: &str,
    row: &db::AppRow,
    path: Option<&str>,
    metered: bool,
) -> Response {
    if parts.method != Method::GET && parts.method != Method::HEAD {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed.");
    }
    let Some(path) = path else {
        return plain(StatusCode::NOT_FOUND, "Not found.");
    };
    if path == "/_r" || path.starts_with("/_r/") {
        let Some((release, key)) = pinned(path) else {
            return ctx.err(Code::NotFound).into_response();
        };
        if !row.pinned_servable {
            return ctx.err(Code::NotFound).into_response();
        }
        let manifest = match st.manifests.get(&st.kernel, app, release).await {
            Ok(Some(m)) => m,
            Ok(None) => return ctx.err(Code::NotFound).into_response(),
            Err(e) => return e.into_response(),
        };
        return finish(st, ctx, parts, &manifest, key, Some(IMMUTABLE), metered).await;
    }
    let Some(active) = row.active_release.as_deref() else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "No release is active.");
    };
    let manifest = match st.manifests.get(&st.kernel, app, active).await {
        Ok(Some(m)) => m,
        Ok(None) => return plain(StatusCode::SERVICE_UNAVAILABLE, "No release is active."),
        Err(e) => return e.into_response(),
    };
    match routing::resolve(&manifest, path, parts.uri.query()) {
        Route::Redirect { location, status } => redirect(&location, status),
        Route::File(key) => finish(st, ctx, parts, &manifest, &key, None, metered).await,
        Route::Missing => plain(StatusCode::NOT_FOUND, "Not found."),
    }
}

pub fn redirect(location: &str, status: u16) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::MOVED_PERMANENTLY);
    let mut r = status.into_response();
    headers::set(&mut r, "location", location);
    headers::set(&mut r, "cache-control", "no-cache");
    r
}

async fn finish(
    st: &Shared,
    ctx: &RequestCtx,
    parts: &Parts,
    m: &Manifest,
    key: &str,
    cache: Option<&str>,
    metered: bool,
) -> Response {
    let Some(planned) = serve_key(st, &parts.method, &parts.headers, m, key, cache).await else {
        return ctx.err(Code::NotFound).into_response();
    };
    if metered && !st.egress.try_consume(&m.app, planned.body_bytes).await {
        return ctx.err(Code::EgressBudgetExhausted)
            .fix("This site reached its monthly transfer budget; try again next month or ask an operator to raise it.")
            .into_response();
    }
    let mut response = planned.response;
    if m.cross_origin_resource.iter().any(|f| f == key) {
        headers::set(&mut response, "cross-origin-resource-policy", "cross-origin");
    }
    headers::release_tag(&mut response, &m.app, &m.release);
    response
}

//! Serving on an app origin, in the order docs/RELEASES.md fixes: platform paths, pinned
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
    files::{self, FileRef, Prepared, plain},
    headers,
    manifest::Manifest,
    routing::{self, Route},
};

pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Prepare one manifest file of a release. The disk path comes from the manifest key, never from
/// the request, so a path outside the release cannot be named. A `protected` app's files are
/// only for signed-in users with access, so a shared cache may never store them, whatever the
/// manifest says.
pub fn prepare_key(
    st: &Shared,
    method: &Method,
    req: &HeaderMap,
    m: &Manifest,
    key: &str,
    cache_control: Option<&str>,
    protected: bool,
) -> Option<Prepared> {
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
    let cache = if protected {
        private_cache(cache)
    } else {
        cache.to_owned()
    };
    Some(files::prepare(method, req, &f, &cache))
}

/// `cache` with any `public` or `private` directive replaced by one leading `private`; other
/// directives (`max-age`, `immutable`, `no-cache`) stay.
fn private_cache(cache: &str) -> String {
    let rest = cache
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.eq_ignore_ascii_case("public") && !d.eq_ignore_ascii_case("private"));
    std::iter::once("private")
        .chain(rest)
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_document(method: &Method, req: &HeaderMap) -> bool {
    let header = |n: &str| req.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    method == Method::GET
        && (header("sec-fetch-dest") == "document" || header(header::ACCEPT.as_str()).contains("text/html"))
}

/// A subresource request (not a navigation) another origin's page made, by the browser's own
/// `Sec-Fetch-Site`. The app cookie is `SameSite=Lax`, so a sibling app on the same site could
/// otherwise run a protected app's scripts with the viewer's session. Requests without the
/// header (older browsers, scripts) are not judged here.
fn other_site_subresource(req: &HeaderMap) -> bool {
    let header = |n: &str| req.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    matches!(header("sec-fetch-site"), "same-site" | "cross-site") && header("sec-fetch-mode") != "navigate"
}

fn encode_return_to_str(raw: &str) -> String {
    let candidate = if raw.starts_with("//") {
        std::borrow::Cow::Owned(format!("/{}", raw.trim_start_matches('/')))
    } else if raw.starts_with('/') {
        std::borrow::Cow::Borrowed(raw)
    } else {
        return "%2F".to_owned();
    };
    let safe = !candidate.contains('\\')
        && candidate.len() <= 2048
        && candidate.bytes().all(|b| (0x21..0x7f).contains(&b));
    if safe {
        return url::form_urlencoded::byte_serialize(candidate.as_bytes()).collect();
    }
    "%2F".to_owned()
}

fn login_redirect(uri: &axum::http::Uri) -> Response {
    let raw = uri.path_and_query().map_or("/", |p| p.as_str());
    let encoded = encode_return_to_str(raw);
    let mut response = Redirect::to(&format!("/_mw/auth/login?return_to={encoded}")).into_response();
    headers::set(&mut response, "cache-control", "no-store");
    response
}

/// `Some(response)` when the request may not read this protected app's files.
async fn protected_gate(
    st: &Shared,
    ctx: &RequestCtx,
    app: &str,
    session: Option<&Session>,
    parts: &Parts,
) -> Option<Response> {
    if other_site_subresource(&parts.headers) {
        return Some(ctx.err(Code::Forbidden).into_response());
    }
    let session = session.filter(|s| s.kind == SessionKind::App && s.app_id.as_deref() == Some(app));
    let Some(session) = session else {
        if is_document(&parts.method, &parts.headers) {
            return Some(login_redirect(&parts.uri));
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

/// The platform namespace on app origins: `/_mw` itself and everything under `/_mw/`. No
/// route answers bare `/_mw`, but it is still reserved, so an app's files or SPA never serve it.
/// The server's origin guard (server/src/origin_paths.rs) uses this same test.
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
        route(st, ctx, parts, app, &row, decoded.as_deref()).await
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
        return finish(st, ctx, parts, &manifest, key, Some(IMMUTABLE), row.protected).await;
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
        Route::File(key) => finish(st, ctx, parts, &manifest, &key, None, row.protected).await,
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
    protected: bool,
) -> Response {
    let Some(prepared) = prepare_key(st, &parts.method, &parts.headers, m, key, cache, protected) else {
        return ctx.err(Code::NotFound).into_response();
    };
    // Every public-app byte counts toward the egress budget, signed in or not.
    let lease = if protected {
        None
    } else {
        let Some(lease) = st.egress.try_reserve(&m.app, prepared.body_bytes()).await else {
            return ctx
                .err(Code::EgressBudgetExhausted)
                .fix("This site reached its monthly transfer budget; try again next month or ask an operator to raise it.")
                .into_response();
        };
        Some(lease)
    };
    let mut response = prepared.into_response(lease).await;
    // A file the manifest lists in `cross_origin_resource` is `cross-origin`, on a protected app
    // too (the publisher's opt-in). Every other protected file is `same-origin`, whatever the
    // operator's policy says: the browser cache is keyed by site, so a sibling app could read a
    // cached copy without a request reaching `protected_gate`. Browsers check this header on
    // cached responses too.
    if m.cross_origin_resource.iter().any(|f| f == key) {
        headers::set(&mut response, "cross-origin-resource-policy", "cross-origin");
    } else if protected {
        headers::set(&mut response, "cross-origin-resource-policy", "same-origin");
    }
    headers::release_tag(&mut response, &m.app, &m.release);
    response
}

#[cfg(test)]
mod tests {
    use super::{encode_return_to_str, login_redirect, private_cache};

    #[test]
    fn private_cache_replaces_a_manifest_public_directive() {
        assert_eq!(private_cache("Public,max-age=600"), "private, max-age=600");
        assert_eq!(private_cache("no-cache"), "private, no-cache");
    }

    #[test]
    fn login_redirect_normalizes_leading_slashes_and_sets_no_store() {
        let uri = axum::http::Uri::builder()
            .path_and_query("//foo/bar?x=1")
            .build()
            .expect("valid test uri");
        let resp = login_redirect(&uri);
        assert_eq!(resp.status(), axum::http::StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/_mw/auth/login?return_to=%2Ffoo%2Fbar%3Fx%3D1")
        );
        assert_eq!(
            resp.headers().get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let root_slashes = axum::http::Uri::builder()
            .path_and_query("///")
            .build()
            .expect("valid test uri");
        let root_resp = login_redirect(&root_slashes);
        assert_eq!(
            root_resp.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/_mw/auth/login?return_to=%2F")
        );
    }

    #[test]
    fn return_to_falls_back_to_root_when_unsafe_or_over_limit() {
        // A 2,048-byte normalized deep link with query expands past 2,048 bytes when form-encoded
        // (`/` -> `%2F`, `?` -> `%3F`, `=` -> `%3D`), so length must be checked before encoding to
        // match `access::login::valid_return_to`.
        let exact_max = format!("/report?q={}", "a".repeat(2038));
        assert_eq!(exact_max.len(), 2048);
        let exact_uri = axum::http::Uri::builder()
            .path_and_query(exact_max.as_str())
            .build()
            .expect("valid exact uri");
        let exact_encoded = encode_return_to_str(exact_uri.path_and_query().map_or("/", |p| p.as_str()));
        assert!(exact_encoded.len() > 2048);
        assert_ne!(exact_encoded, "%2F");
        let query = format!("return_to={exact_encoded}");
        let decoded = url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == "return_to")
            .map(|(_, v)| v.into_owned());
        assert_eq!(decoded.as_deref(), Some(exact_max.as_str()));

        let too_long = format!("/report?q={}", "a".repeat(2039));
        assert_eq!(too_long.len(), 2049);
        let long_uri = axum::http::Uri::builder()
            .path_and_query(too_long.as_str())
            .build()
            .expect("valid long uri");
        let long_resp = login_redirect(&long_uri);
        assert_eq!(
            long_resp.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/_mw/auth/login?return_to=%2F")
        );

        assert_eq!(encode_return_to_str("/\\evil"), "%2F");
        assert_eq!(encode_return_to_str("/with space"), "%2F");
        assert_eq!(encode_return_to_str("/bad\x7f"), "%2F");
        assert_eq!(encode_return_to_str("relative"), "%2F");
    }
}

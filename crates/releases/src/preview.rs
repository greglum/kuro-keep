//! Operator-only, read-only preview of one validated release on the preview origin.
//!
//! Framed previews use `__Host-mw_preview_frame` (`SameSite=None; Partitioned`, DB prefix
//! `"frame:"`) in `sandbox="allow-scripts"`; top-level previews use `__Host-mw_preview`
//! (`SameSite=Lax`, DB prefix `"top:"`) with `allow-same-origin`. Strict Fetch Metadata enforces
//! mode isolation, blocks `same-site` subresources before egress, and keeps `CORP: same-origin`
//! on top-level responses, sibling blocks, and errors. Cookieless `cross-site` CORS requests on
//! `/_r/<release>/` of public apps charge the app's public egress budget.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, Method, StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Body, Code, Config,
    audit::{self, Event},
    config::OriginKind,
    context::{Operator, RequestCtx},
    sha256_hex,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

use crate::{
    Shared,
    app_origin::{IMMUTABLE, is_platform, pinned, prepare_key, redirect},
    files::{self, plain},
    headers,
    manifest::Manifest,
    routing::{self, Route},
};

const TOKEN_SECS: i64 = 60;
const ACCESS_SECS: i64 = 30 * 60;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePreview {
    app: String,
    release: String,
}

fn random_token() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

#[utoipa::path(post, path = "/api/v1/admin/previews", tag = "releases", request_body = serde_json::Value, responses((status = 201, description = "A one-time preview URL", body = serde_json::Value), (status = "4XX", description = "Refused: stable error code, with `field` and `fix` where known", body = kernel::openapi::ErrorBody), (status = "5XX", description = "Unavailable or internal error", body = kernel::openapi::ErrorBody)))]
pub async fn create(
    State(st): State<Arc<Shared>>,
    ctx: RequestCtx,
    Operator(session): Operator,
    Body(body): Body<CreatePreview>,
) -> ApiResult<Response> {
    let Some(origin) = st
        .kernel
        .config
        .origins
        .iter()
        .find(|o| o.kind == OriginKind::Preview)
    else {
        return Err(ApiError::with_message(
            Code::Unavailable,
            "No preview origin is configured.",
        ));
    };
    let validated: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM releases r JOIN apps a ON a.id = r.app_id AND a.enabled
          WHERE r.app_id = $1 AND r.release_id = $2 AND r.state = 'validated')",
    )
    .bind(&body.app)
    .bind(&body.release)
    .fetch_one(&st.kernel.db)
    .await?;
    if !validated {
        return Err(ctx.err(Code::NotFound));
    }
    let token = random_token();
    let mut tx = st.kernel.db.begin().await?;
    sqlx::query(
        "INSERT INTO preview_tokens (token_hash, principal_id, app_id, release_id, expires_at)
         VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5))",
    )
    .bind(sha256_hex(&token))
    .bind(session.principal.id)
    .bind(&body.app)
    .bind(&body.release)
    .bind(TOKEN_SECS as f64)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut *tx,
        Event::success(
            session.principal.id,
            ctx.id,
            "preview.create",
            ("release", &format!("{}@{}", body.app, body.release)),
            json!({}),
        ),
    )
    .await?;
    tx.commit().await?;
    let url = format!("{}/_preview/{token}", origin.public_url.trim_end_matches('/'));
    Ok((
        StatusCode::CREATED,
        Json(json!({ "url": url, "expires_in": TOKEN_SECS })),
    )
        .into_response())
}

const PREVIEW_COOKIE: &str = "__Host-mw_preview";
const PREVIEW_FRAME_COOKIE: &str = "__Host-mw_preview_frame";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewMode {
    TopLevel,
    Framed,
}

impl PreviewMode {
    fn cookie_name(self, c: &Config) -> &'static str {
        c.cookie_name(match self {
            Self::TopLevel => PREVIEW_COOKIE,
            Self::Framed => PREVIEW_FRAME_COOKIE,
        })
    }

    fn hash(self, access: &str) -> String {
        let p = if self == Self::TopLevel { "top:" } else { "frame:" };
        sha256_hex(format!("{p}{access}"))
    }

    fn set_cookie(self, c: &Config, access: &str) -> String {
        let n = self.cookie_name(c);
        let (attrs, sec) = match self {
            Self::TopLevel => ("SameSite=Lax", if c.secure_cookies() { "; Secure" } else { "" }),
            Self::Framed => ("SameSite=None; Partitioned", "; Secure"),
        };
        format!("{n}={access}; Path=/; Max-Age={ACCESS_SECS}; HttpOnly{sec}; {attrs}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchMeta<'a> {
    Absent,
    Present(&'a str, &'a str, &'a str),
}

fn fetch_hdr<'a>(h: &'a HeaderMap, name: &'static str) -> Result<Option<&'a str>, ()> {
    let mut vals = h.get_all(name).iter();
    let Some(first) = vals.next() else { return Ok(None) };
    if vals.next().is_some() {
        return Err(());
    }
    first
        .to_str()
        .ok()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
        .map(Some)
        .ok_or(())
}

fn parse_fetch_meta(headers: &HeaderMap) -> Result<FetchMeta<'_>, ()> {
    match (
        fetch_hdr(headers, "sec-fetch-site")?,
        fetch_hdr(headers, "sec-fetch-mode")?,
        fetch_hdr(headers, "sec-fetch-dest")?,
    ) {
        (None, None, None) => Ok(FetchMeta::Absent),
        (Some(s), Some(m), Some(d)) => Ok(FetchMeta::Present(s, m, d)),
        _ => Err(()),
    }
}

#[derive(Clone, Copy)]
enum PolicyKind {
    Absent,
    TopNav,
    FramedNav,
    SameOriginSub,
    CrossSiteSub,
}

impl PolicyKind {
    fn cookie_mode(self) -> PreviewMode {
        match self {
            Self::FramedNav | Self::CrossSiteSub => PreviewMode::Framed,
            Self::Absent | Self::TopNav | Self::SameOriginSub => PreviewMode::TopLevel,
        }
    }

    fn allow_metered(self) -> bool {
        matches!(self, Self::Absent | Self::CrossSiteSub)
    }

    fn flags(self, status: StatusCode, metered: bool) -> (bool, bool) {
        let ok = status.is_success() || status == StatusCode::NOT_MODIFIED;
        match self {
            Self::Absent => (false, metered && ok),
            Self::TopNav => (true, false),
            Self::FramedNav => (false, ok || status.is_redirection()),
            Self::SameOriginSub => (false, false),
            Self::CrossSiteSub => (false, ok),
        }
    }
}

fn nav_mode(site: &str, dest: &str) -> Option<PreviewMode> {
    match (dest, site) {
        ("document", "none" | "same-origin" | "same-site" | "cross-site") => Some(PreviewMode::TopLevel),
        ("iframe", "same-site" | "cross-site") => Some(PreviewMode::Framed),
        _ => None,
    }
}

const SUBRESOURCE_DESTS: &[&str] = &[
    "audio",
    "audioworklet",
    "empty",
    "font",
    "image",
    "json",
    "manifest",
    "paintworklet",
    "script",
    "style",
    "track",
    "video",
    "xslt",
];

fn consume_policy(meta: FetchMeta<'_>) -> Option<(PreviewMode, bool, bool)> {
    match meta {
        FetchMeta::Absent => None,
        FetchMeta::Present(site, "navigate", dest) => {
            let m = nav_mode(site, dest)?;
            Some((m, m == PreviewMode::TopLevel, m == PreviewMode::Framed))
        }
        FetchMeta::Present(..) => None,
    }
}

fn serve_policy(meta: FetchMeta<'_>) -> Option<PolicyKind> {
    match meta {
        FetchMeta::Absent => Some(PolicyKind::Absent),
        FetchMeta::Present(site, "navigate", dest) => match nav_mode(site, dest)? {
            PreviewMode::TopLevel => Some(PolicyKind::TopNav),
            PreviewMode::Framed => Some(PolicyKind::FramedNav),
        },
        FetchMeta::Present(site, mode, dest)
            if matches!(mode, "no-cors" | "cors" | "same-origin") && SUBRESOURCE_DESTS.contains(&dest) =>
        {
            match site {
                "same-origin" => Some(PolicyKind::SameOriginSub),
                "cross-site" => Some(PolicyKind::CrossSiteSub),
                _ => None,
            }
        }
        FetchMeta::Present(..) => None,
    }
}

/// Preview access stays valid only while its operator is still an operator and the release is
/// still validated (retiring a release ends its previews).
macro_rules! access_join {
    () => {
        " FROM preview_access pa
           JOIN principals p ON p.id = pa.principal_id AND p.is_operator
           JOIN releases r ON r.app_id = pa.app_id AND r.release_id = pa.release_id AND r.state = 'validated'
           JOIN apps a ON a.id = pa.app_id AND a.enabled
          WHERE pa.expires_at > now()"
    };
}

async fn access_by_cookie(
    st: &Shared,
    headers: &HeaderMap,
    mode: PreviewMode,
) -> Result<Option<(String, String)>, ApiError> {
    let Some(value) =
        kernel::context::cookie(headers, mode.cookie_name(&st.kernel.config)).filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    Ok(sqlx::query_as(concat!(
        "SELECT pa.app_id, pa.release_id",
        access_join!(),
        " AND pa.access_hash = $1"
    ))
    .bind(mode.hash(value))
    .fetch_optional(&st.kernel.db)
    .await?)
}

async fn app_previewing(st: &Shared, release: &str) -> Result<Option<String>, ApiError> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT pa.app_id",
        access_join!(),
        " AND pa.release_id = $1
          AND a.asset_visibility = 'public'
        ORDER BY pa.created_at DESC LIMIT 1"
    ))
    .bind(release)
    .fetch_optional(&st.kernel.db)
    .await?)
}

async fn consume(
    st: &Shared,
    ctx: &RequestCtx,
    token: &str,
    meta: FetchMeta<'_>,
) -> Result<(Response, (bool, bool)), ApiError> {
    let Some((mode, top_level, corp)) = consume_policy(meta) else {
        return Err(ctx.err(Code::Forbidden));
    };
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ctx.err(Code::Forbidden));
    }
    let mut tx = st.kernel.db.begin().await?;
    let row: Option<(uuid::Uuid, String, String)> = sqlx::query_as(
        "UPDATE preview_tokens t SET used_at = now()
           FROM principals p, apps a
          WHERE t.token_hash = $1 AND t.used_at IS NULL AND t.expires_at > now()
            AND p.id = t.principal_id AND p.is_operator AND a.id = t.app_id AND a.enabled
          RETURNING t.principal_id, t.app_id, t.release_id",
    )
    .bind(sha256_hex(token))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((principal, app, release)) = row else {
        return Err(ctx.err(Code::Forbidden));
    };
    let access = random_token();
    sqlx::query(
        "INSERT INTO preview_access (access_hash, principal_id, app_id, release_id, expires_at)
         VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5))",
    )
    .bind(mode.hash(&access))
    .bind(principal)
    .bind(&app)
    .bind(&release)
    .bind(ACCESS_SECS as f64)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut *tx,
        Event::success(
            principal,
            ctx.id,
            "preview.open",
            ("release", &format!("{app}@{release}")),
            json!({}),
        ),
    )
    .await?;
    tx.commit().await?;
    let mut r = redirect("/", 302);
    headers::set(&mut r, "set-cookie", &mode.set_cookie(&st.kernel.config, &access));
    // Top-level previews share the preview origin's storage (`allow-same-origin`), so start empty.
    // Cookies are not cleared: the preview cookie is set on this same response.
    headers::set(&mut r, "clear-site-data", "\"storage\", \"cache\"");
    Ok((r, (top_level, corp)))
}

fn apply_preview_policy(response: &mut Response, management_url: &str, top_level: bool, corp: bool) {
    headers::preview_policy_with_corp(response, management_url.trim_end_matches('/'), top_level, corp);
}

fn apply_pinned_cors(response: &mut Response, metered: bool) {
    if metered {
        headers::set(response, "access-control-allow-origin", "*");
    }
}

pub async fn serve(st: &Shared, ctx: &RequestCtx, parts: &Parts) -> Response {
    let (mut response, (top_level, corp)) = match inner(st, ctx, parts).await {
        Ok(ok) => ok,
        Err(e) => (e.into_response(), (false, false)),
    };
    apply_preview_policy(
        &mut response,
        &st.kernel.config.management_origin().public_url,
        top_level,
        corp,
    );
    response
}

async fn inner(st: &Shared, ctx: &RequestCtx, parts: &Parts) -> Result<(Response, (bool, bool)), ApiError> {
    let meta = parse_fetch_meta(&parts.headers).map_err(|()| ctx.err(Code::Forbidden))?;
    if parts.headers.contains_key("service-worker") {
        return Err(ctx.err(Code::Forbidden));
    }
    let raw = parts.uri.path();
    if let Some(token) = raw.strip_prefix("/_preview/") {
        if parts.method != Method::GET {
            return Err(ctx.err(Code::Forbidden));
        }
        return consume(st, ctx, token, meta).await;
    }
    if parts.method != Method::GET && parts.method != Method::HEAD {
        return Err(ctx.err(Code::Forbidden));
    }
    let policy = serve_policy(meta).ok_or_else(|| ctx.err(Code::Forbidden))?;
    let access = access_by_cookie(st, &parts.headers, policy.cookie_mode()).await?;
    let Some(path) = files::decode_path(raw) else {
        return Err(ctx.err(Code::Forbidden));
    };
    if let Some((release, key)) = pinned(&path) {
        let (app, metered) = match access {
            Some((app, r)) if r == release => (Some(app), false),
            _ if policy.allow_metered() => (app_previewing(st, release).await?, true),
            _ => (None, false),
        };
        let Some(app) = app else {
            return Err(ctx.err(Code::Forbidden));
        };
        let Some(m) = st.manifests.get(&st.kernel, &app, release).await? else {
            return Err(ctx.err(Code::NotFound));
        };
        let mut r = file(st, ctx, parts, &m, key, Some(metered)).await?;
        apply_pinned_cors(&mut r, metered);
        let flags = policy.flags(r.status(), metered);
        return Ok((r, flags));
    }
    let Some((app, release)) = access else {
        return Err(ctx.err(Code::Forbidden));
    };
    if is_platform(raw) || is_platform(&path) || path.starts_with("/_r") {
        return Err(ctx.err(Code::NotFound));
    }
    let Some(m) = st.manifests.get(&st.kernel, &app, &release).await? else {
        return Err(ctx.err(Code::Forbidden));
    };
    let r = match routing::resolve(&m, &path, parts.uri.query()) {
        Route::Redirect { location, status } => redirect(&location, status),
        Route::File(key) => file(st, ctx, parts, &m, &key, None).await?,
        Route::Missing => plain(StatusCode::NOT_FOUND, "Not found."),
    };
    let flags = policy.flags(r.status(), false);
    Ok((r, flags))
}

async fn file(
    st: &Shared,
    ctx: &RequestCtx,
    parts: &Parts,
    m: &Manifest,
    key: &str,
    // `Some(metered)` for a release-pinned `/_r/` file, `None` for a routed path.
    pinned: Option<bool>,
) -> Result<Response, ApiError> {
    let cache = pinned.map(|_| IMMUTABLE);
    let metered = pinned.unwrap_or(false);
    // `preview_policy` replaces cache-control with `no-store` on every preview response.
    let Some(prepared) = prepare_key(st, &parts.method, &parts.headers, m, key, cache, false) else {
        return Err(ctx.err(Code::NotFound));
    };
    let lease = if metered {
        let Some(lease) = st.egress.try_reserve(&m.app, prepared.body_bytes()).await else {
            return Err(ctx.err(Code::EgressBudgetExhausted).fix("This site reached its monthly transfer budget; try again next month or ask an operator to raise it."));
        };
        Some(lease)
    } else {
        None
    };
    let mut r = prepared.into_response(lease).await;
    headers::release_tag(&mut r, &m.app, &m.release);
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn preview_policy_and_pinned_cors() {
        let mut r = StatusCode::OK.into_response();
        apply_preview_policy(&mut r, "https://console.example.com///", false, true);
        let csp = r.headers()["content-security-policy"].to_str().expect("csp");
        assert!(csp.contains("frame-ancestors https://console.example.com;") && !csp.contains("com/;"));
        assert!(csp.ends_with("; sandbox allow-scripts"));
        assert_eq!(r.headers()["cross-origin-resource-policy"], "cross-origin");
        apply_pinned_cors(&mut r, true);
        assert_eq!(r.headers()["access-control-allow-origin"], "*");

        let mut top = StatusCode::OK.into_response();
        apply_preview_policy(&mut top, "https://console.example.com/", true, false);
        assert!(
            top.headers()["content-security-policy"]
                .to_str()
                .expect("csp")
                .ends_with("allow-same-origin")
        );
        assert_eq!(top.headers()["cross-origin-resource-policy"], "same-origin");
        apply_pinned_cors(&mut top, false);
        assert!(!top.headers().contains_key("access-control-allow-origin"));
    }

    #[test]
    fn fetch_meta_and_policies_enforce_mode_isolation() {
        let m = FetchMeta::Present;
        assert_eq!(parse_fetch_meta(&HeaderMap::new()), Ok(FetchMeta::Absent));
        let mut h = HeaderMap::new();
        h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert_eq!(parse_fetch_meta(&h), Err(()));
        h.insert("sec-fetch-mode", HeaderValue::from_static("no-cors"));
        h.insert("sec-fetch-dest", HeaderValue::from_static("image"));
        assert_eq!(parse_fetch_meta(&h), Ok(m("cross-site", "no-cors", "image")));
        h.append("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert_eq!(parse_fetch_meta(&h), Err(()));

        assert!(consume_policy(FetchMeta::Absent).is_none());
        assert_eq!(
            consume_policy(m("none", "navigate", "document")),
            Some((PreviewMode::TopLevel, true, false))
        );
        assert_eq!(
            consume_policy(m("same-site", "navigate", "iframe")),
            Some((PreviewMode::Framed, false, true))
        );
        assert!(consume_policy(m("same-origin", "navigate", "iframe")).is_none());
        assert_ne!(PreviewMode::TopLevel.hash("t"), PreviewMode::Framed.hash("t"));
        assert!(serve_policy(m("same-site", "no-cors", "script")).is_none());
        assert!(serve_policy(m("cross-site", "cors", "worker")).is_none());
        assert!(serve_policy(m("cross-site", "no-cors", "bogus")).is_none());
        let mut comma = HeaderMap::new();
        comma.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        comma.insert("sec-fetch-mode", HeaderValue::from_static("no-cors"));
        comma.insert("sec-fetch-dest", HeaderValue::from_static("script, iframe"));
        assert_eq!(parse_fetch_meta(&comma), Err(()));
        let framed = serve_policy(m("cross-site", "navigate", "iframe")).expect("framed");
        assert_eq!(framed.flags(StatusCode::FOUND, false), (false, true));
        assert_eq!(framed.flags(StatusCode::NOT_FOUND, false), (false, false));
    }
}

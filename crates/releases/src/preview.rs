//! Operator-only, read-only preview of one validated release on the preview origin.
//!
//! Framed previews use `__Host-mw_preview_frame` (`SameSite=None; Partitioned`, DB prefix
//! `"frame:"`) inside `sandbox="allow-scripts allow-same-origin"`; top-level previews use
//! `__Host-mw_preview` (`SameSite=Lax`, DB prefix `"top:"`). Fetch Metadata restricts
//! cookie-authenticated subresources to `same-origin` (`CORP: same-origin`), blocking `same-site`
//! and `cross-site` sibling access while cookieless `cross-site` CORS on public `/_r/` assets
//! meters public egress.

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
    CrossSiteCors,
}

impl PolicyKind {
    fn cookie_modes(self) -> &'static [PreviewMode] {
        const BOTH: &[PreviewMode] = &[PreviewMode::Framed, PreviewMode::TopLevel];
        match self {
            Self::TopNav => &[PreviewMode::TopLevel],
            Self::FramedNav => &[PreviewMode::Framed],
            Self::SameOriginSub => BOTH,
            Self::Absent | Self::CrossSiteCors => &[],
        }
    }

    fn allow_metered(self) -> bool {
        matches!(self, Self::Absent | Self::CrossSiteCors)
    }

    fn flags(self, status: StatusCode, metered: bool) -> (bool, bool) {
        let ok = status.is_success() || status == StatusCode::NOT_MODIFIED;
        match self {
            Self::Absent | Self::CrossSiteCors => (false, metered && ok),
            Self::TopNav => (true, false),
            Self::FramedNav => (false, ok || status.is_redirection()),
            Self::SameOriginSub => (false, false),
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

fn serve_policy(meta: FetchMeta<'_>, has_cookie: bool) -> Option<PolicyKind> {
    match meta {
        FetchMeta::Absent => Some(PolicyKind::Absent),
        FetchMeta::Present(site, "navigate", dest) => match nav_mode(site, dest)? {
            PreviewMode::TopLevel => Some(PolicyKind::TopNav),
            PreviewMode::Framed => Some(PolicyKind::FramedNav),
        },
        FetchMeta::Present("same-origin", mode, dest)
            if matches!(mode, "no-cors" | "cors" | "same-origin") && SUBRESOURCE_DESTS.contains(&dest) =>
        {
            Some(PolicyKind::SameOriginSub)
        }
        FetchMeta::Present("cross-site", "cors", dest)
            if !has_cookie && SUBRESOURCE_DESTS.contains(&dest) =>
        {
            Some(PolicyKind::CrossSiteCors)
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

async fn access_by_cookies(
    st: &Shared,
    headers: &HeaderMap,
    modes: &[PreviewMode],
    release: Option<&str>,
) -> Result<Option<(String, String)>, ApiError> {
    let hashes: Vec<String> = modes
        .iter()
        .filter_map(|m| {
            let v = kernel::context::cookie(headers, m.cookie_name(&st.kernel.config))?;
            (v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())).then(|| m.hash(v))
        })
        .collect();
    if hashes.is_empty() {
        return Ok(None);
    }
    Ok(sqlx::query_as(concat!(
        "SELECT pa.app_id, pa.release_id",
        access_join!(),
        " AND pa.access_hash = ANY($1)
          AND ($2::text IS NULL OR pa.release_id = $2)
        ORDER BY pa.created_at DESC LIMIT 1"
    ))
    .bind(&hashes)
    .bind(release)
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
        "INSERT INTO preview_access (access_hash, principal_id, app_id, release_id, created_at, expires_at)
         VALUES ($1, $2, $3, $4, clock_timestamp(), now() + make_interval(secs => $5))",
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
    // Previews share storage under `allow-same-origin`, so clear storage and cache on open.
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
    let has_cookie = parts.headers.contains_key(axum::http::header::COOKIE);
    let policy = serve_policy(meta, has_cookie).ok_or_else(|| ctx.err(Code::Forbidden))?;
    let Some(path) = files::decode_path(raw) else {
        return Err(ctx.err(Code::Forbidden));
    };
    let pin = pinned(&path);
    let access = access_by_cookies(st, &parts.headers, policy.cookie_modes(), pin.map(|(r, _)| r)).await?;
    if let Some((release, key)) = pin {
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
#[path = "preview_tests.rs"]
mod tests;

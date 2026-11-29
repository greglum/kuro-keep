//! Operator-only, read-only preview of one validated release on the preview origin.
//!
//! Design: the console frames `<preview>/_preview/<token>` in an iframe with
//! `sandbox="allow-scripts"`. The token (60 s, single use) opens a preview access record for
//! 30 minutes and sets an `HttpOnly; Secure; SameSite=None; Partitioned` cookie, because the
//! framed document has an opaque origin and its no-cors requests (images, media, classic
//! scripts, navigations) are cross-site for cookie purposes. CORS-mode requests from an opaque
//! origin (the site's `import()` of its entry from `start-app.js`, its `crossorigin` module
//! preloads, fonts) carry no cookies at all, so
//! release-pinned `/_r/<release>/` files on this origin are also served while any unexpired
//! preview access exists for that release of a public app, with
//! `access-control-allow-origin: *`, and those cookieless bytes count toward the app's public
//! egress budget. Protected apps' files always need the cookie, as does every other path. The
//! origin has no API: anything else is 403. A disabled app ends its previews. A top-level visit
//! of the one-time URL gets `allow-same-origin` in its CSP sandbox so its own subresource
//! requests carry the cookie (see `headers::preview_policy`); service-worker scripts are refused.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, Method, StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use kernel::{
    ApiError, ApiResult, Body, Code,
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

async fn access_by_cookie(st: &Shared, headers: &HeaderMap) -> Result<Option<(String, String)>, ApiError> {
    let Some(value) = kernel::context::cookie(headers, st.kernel.config.cookie_name(PREVIEW_COOKIE)) else {
        return Ok(None);
    };
    Ok(sqlx::query_as(concat!(
        "SELECT pa.app_id, pa.release_id",
        access_join!(),
        " AND pa.access_hash = $1"
    ))
    .bind(sha256_hex(value))
    .fetch_optional(&st.kernel.db)
    .await?)
}

async fn app_previewing(st: &Shared, release: &str) -> Result<Option<String>, ApiError> {
    let apps: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT DISTINCT pa.app_id",
        access_join!(),
        " AND pa.release_id = $1
          AND a.asset_visibility = 'public'
        LIMIT 2"
    ))
    .bind(release)
    .fetch_all(&st.kernel.db)
    .await?;
    match apps.as_slice() {
        [app] => Ok(Some(app.clone())),
        _ => Ok(None),
    }
}

async fn consume(st: &Shared, ctx: &RequestCtx, token: &str) -> Result<Response, ApiError> {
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
    .bind(sha256_hex(&access))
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
    let cookie = format!(
        "{}={access}; Path=/; Max-Age={ACCESS_SECS}; HttpOnly; Secure; SameSite=None; Partitioned",
        st.kernel.config.cookie_name(PREVIEW_COOKIE)
    );
    headers::set(&mut r, "set-cookie", &cookie);
    // Top-level previews share the preview origin's storage (`allow-same-origin`), so a release
    // previewed earlier could leave data behind for this one. Start every preview empty. Cookies
    // are not cleared: the preview cookie is set on this same response.
    headers::set(&mut r, "clear-site-data", "\"storage\", \"cache\"");
    Ok(r)
}

fn apply_preview_policy(response: &mut Response, management_url: &str, top_level: bool) {
    headers::preview_policy(response, management_url.trim_end_matches('/'), top_level);
}

fn apply_pinned_cors(response: &mut Response, metered: bool) {
    if metered {
        headers::set(response, "access-control-allow-origin", "*");
    }
}

pub async fn serve(st: &Shared, ctx: &RequestCtx, parts: &Parts) -> Response {
    let mut response = match inner(st, ctx, parts).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    };
    let top_level = parts
        .headers
        .get("sec-fetch-dest")
        .is_some_and(|v| v.as_bytes() == b"document");
    apply_preview_policy(
        &mut response,
        &st.kernel.config.management_origin().public_url,
        top_level,
    );
    response
}

async fn inner(st: &Shared, ctx: &RequestCtx, parts: &Parts) -> Result<Response, ApiError> {
    let raw = parts.uri.path();
    if let Some(token) = raw.strip_prefix("/_preview/") {
        if parts.method != Method::GET {
            return Err(ctx.err(Code::Forbidden));
        }
        return consume(st, ctx, token).await;
    }
    if parts.method != Method::GET && parts.method != Method::HEAD {
        return Err(ctx.err(Code::Forbidden));
    }
    // A service worker would outlive the preview and could answer for other releases on this
    // origin; browsers mark its script request with `Service-Worker: script`.
    if parts.headers.contains_key("service-worker") {
        return Err(ctx.err(Code::Forbidden));
    }
    let access = access_by_cookie(st, &parts.headers).await?;
    let Some(path) = files::decode_path(raw) else {
        return Err(ctx.err(Code::Forbidden));
    };
    if let Some((release, key)) = pinned(&path) {
        let (app, metered) = match access {
            Some((app, r)) if r == release => (Some(app), false),
            // Cookieless requests are charged to the app's public egress budget.
            _ => (app_previewing(st, release).await?, true),
        };
        let Some(app) = app else {
            return Err(ctx.err(Code::Forbidden));
        };
        let Some(m) = st.manifests.get(&st.kernel, &app, release).await? else {
            return Err(ctx.err(Code::NotFound));
        };
        let mut r = file(st, ctx, parts, &m, key, Some(metered)).await?;
        apply_pinned_cors(&mut r, metered);
        return Ok(r);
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
    match routing::resolve(&m, &path, parts.uri.query()) {
        Route::Redirect { location, status } => Ok(redirect(&location, status)),
        Route::File(key) => file(st, ctx, parts, &m, &key, None).await,
        Route::Missing => Ok(plain(StatusCode::NOT_FOUND, "Not found.")),
    }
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

    #[test]
    fn preview_policy_trims_trailing_slash_from_frame_ancestors() {
        let mut framed = StatusCode::OK.into_response();
        apply_preview_policy(&mut framed, "https://console.example.com/", false);
        let csp = framed
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .expect("csp header");
        assert!(
            csp.contains("frame-ancestors https://console.example.com;"),
            "{csp}"
        );
        assert!(!csp.contains("https://console.example.com/;"), "{csp}");
        assert!(csp.ends_with("; sandbox allow-scripts"), "{csp}");

        let mut top = StatusCode::OK.into_response();
        apply_preview_policy(&mut top, "https://console.example.com///", true);
        let top_csp = top
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .expect("csp header");
        assert!(
            top_csp.contains("frame-ancestors https://console.example.com;"),
            "{top_csp}"
        );
        assert!(
            top_csp.ends_with("; sandbox allow-scripts allow-same-origin"),
            "{top_csp}"
        );
    }

    #[test]
    fn pinned_cors_applies_only_to_cookieless_metered_responses() {
        let mut cookieless = StatusCode::OK.into_response();
        apply_pinned_cors(&mut cookieless, true);
        assert_eq!(
            cookieless
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );

        let mut cookie_authed = StatusCode::OK.into_response();
        apply_pinned_cors(&mut cookie_authed, false);
        assert!(
            !cookie_authed
                .headers()
                .contains_key("access-control-allow-origin")
        );
    }
}

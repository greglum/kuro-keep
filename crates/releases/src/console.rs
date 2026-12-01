//! Console static files on the management origin, mounted at `console_base_path`, with a
//! runtime `config.json` derived from configuration so one console build runs anywhere.

use axum::{
    Json,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use kernel::{Code, Kernel, context::RequestCtx};
use percent_encoding::{CONTROLS, utf8_percent_encode};
use serde_json::json;

use crate::{
    files::{self, FileRef, decode_path},
    manifest::valid_rel_path,
};

/// Sanitized console runtime config: public URLs and paths only, never secrets.
pub fn runtime_config(kernel: &Kernel) -> serde_json::Value {
    let c = &kernel.config;
    let management = c.management_origin().public_url.trim_end_matches('/').to_owned();
    json!({
        "apiBase": format!("{management}/api/v1"),
        "authBase": format!("{management}/auth"),
        "basePath": c.console_base_path,
        "managementOrigin": management,
        "managementBasePath": c.console_base_path,
    })
}

fn not_found(ctx: &RequestCtx) -> Response {
    ctx.err(Code::NotFound).into_response()
}

/// `base` when `raw` is exactly the mount without its trailing slash. The build's asset URLs are
/// relative, so they resolve inside the mount only from its trailing-slash URL. Other spellings and
/// malformed mounts such as `//` get no redirect, so the target is never `//host`.
fn add_slash<'a>(raw: &str, base: &'a str) -> Option<&'a str> {
    let plain = !raw.ends_with('/') && !raw.starts_with("//") && !raw.contains('\\');
    (plain && base.strip_suffix('/') == Some(raw)).then_some(base)
}

pub async fn serve(kernel: &Kernel, ctx: &RequestCtx, parts: &Parts) -> Response {
    let raw = parts.uri.path();
    // Platform paths answer JSON and never fall back to the console index.
    if raw.starts_with("/api/") || raw == "/api" || raw.starts_with("/auth/") || raw == "/auth" {
        return not_found(ctx);
    }
    if parts.method != axum::http::Method::GET && parts.method != axum::http::Method::HEAD {
        return not_found(ctx);
    }
    let base = kernel.config.console_base_path.as_str();
    if let Some(base) = add_slash(raw, base) {
        let mut location = base.to_owned();
        if let Some(q) = parts.uri.query().filter(|q| !q.is_empty()) {
            // Non-ASCII bytes are not valid in a `Location` header.
            location.push('?');
            location.extend(utf8_percent_encode(q, CONTROLS));
        }
        return crate::app_origin::redirect(&location, 301);
    }
    let Some(rel) = decode_path(raw).and_then(|p| {
        let with_slash = format!("{p}/");
        p.strip_prefix(base)
            .map(str::to_owned)
            .or_else(|| (with_slash == base).then(String::new))
    }) else {
        return not_found(ctx);
    };
    if rel == "config.json" {
        let mut r = Json(runtime_config(kernel)).into_response();
        crate::headers::set(&mut r, "cache-control", "no-cache");
        return r;
    }
    let dir = &kernel.config.console_dir;
    let candidate = (!rel.is_empty() && valid_rel_path(&rel, 1024)).then(|| dir.join(&rel));
    let (path, key) = match candidate {
        Some(p) if tokio::fs::metadata(&p).await.is_ok_and(|m| m.is_file()) => (p, rel.clone()),
        _ => {
            let last = rel.rsplit('/').next().unwrap_or("");
            if last.contains('.') {
                return files::plain(StatusCode::NOT_FOUND, "Not found.");
            }
            (dir.join("index.html"), "index.html".to_owned())
        }
    };
    let Ok(meta) = tokio::fs::metadata(&path).await else {
        return files::plain(StatusCode::NOT_FOUND, "Console is not installed.");
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let f = FileRef {
        disk: path,
        etag: format!("W/\"{}-{mtime}\"", meta.len()),
        size: meta.len(),
        content_type: files::content_type(&key),
    };
    let cache = if key.starts_with("assets/") {
        crate::app_origin::IMMUTABLE
    } else {
        "no-cache"
    };
    files::prepare(&parts.method, &parts.headers, &f, cache)
        .into_response(None)
        .await
}

//! One static file response: content type, ETag, conditional GET, HEAD and a single byte range.
//! Bodies stream from disk; media is never loaded whole into memory.

use std::{io::SeekFrom, path::PathBuf};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

pub struct FileRef {
    pub disk: PathBuf,
    /// Quoted entity tag, e.g. `"<sha256>"`.
    pub etag: String,
    pub size: u64,
    pub content_type: String,
}

/// A response ready to send plus the body bytes it will put on the wire.
pub struct Planned {
    pub response: Response,
    pub body_bytes: u64,
}

pub fn content_type(path: &str) -> String {
    let mime = mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream");
    let texty = mime.starts_with("text/")
        || matches!(
            mime,
            "application/javascript" | "application/json" | "image/svg+xml"
        );
    if texty {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_owned()
    }
}

pub fn is_html(content_type: &str) -> bool {
    content_type.starts_with("text/html")
}

fn etag_matches(list: &str, etag: &str) -> bool {
    list.split(',')
        .map(str::trim)
        .any(|t| t == "*" || t.trim_start_matches("W/") == etag.trim_start_matches("W/"))
}

enum RangeReq {
    Full,
    Part(u64, u64),
    Unsatisfiable,
}

/// One `bytes=` range. Multiple ranges or malformed values fall back to the full body, which
/// RFC 9110 allows.
fn parse_range(value: &str, size: u64) -> RangeReq {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeReq::Full;
    };
    if spec.contains(',') {
        return RangeReq::Full;
    }
    let Some((a, b)) = spec.trim().split_once('-') else {
        return RangeReq::Full;
    };
    let (start, end) = match (a.parse::<u64>().ok(), b.parse::<u64>().ok()) {
        (Some(s), Some(e)) if s <= e => (s, e.min(size.saturating_sub(1))),
        (Some(_), Some(_)) => return RangeReq::Full,
        (Some(s), None) if b.is_empty() => (s, size.saturating_sub(1)),
        (None, Some(n)) if a.is_empty() => {
            if n == 0 {
                return RangeReq::Unsatisfiable;
            }
            (size.saturating_sub(n), size.saturating_sub(1))
        }
        _ => return RangeReq::Full,
    };
    if size == 0 || start >= size {
        return RangeReq::Unsatisfiable;
    }
    RangeReq::Part(start, end)
}

fn hv(s: &str) -> HeaderValue {
    HeaderValue::from_str(s).unwrap_or_else(|_| HeaderValue::from_static("invalid"))
}

pub async fn respond(method: &Method, req: &HeaderMap, f: &FileRef, cache_control: &str) -> Planned {
    let mut headers = HeaderMap::new();
    headers.insert(header::ETAG, hv(&f.etag));
    headers.insert(header::CACHE_CONTROL, hv(cache_control));
    headers.insert(header::CONTENT_TYPE, hv(&f.content_type));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    let not_modified = req
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| etag_matches(v, &f.etag));
    if not_modified {
        return Planned {
            response: (StatusCode::NOT_MODIFIED, headers).into_response(),
            body_bytes: 0,
        };
    }
    let if_range_ok = req
        .get(header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v.trim() == f.etag);
    let range = match req.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(v) if if_range_ok => parse_range(v, f.size),
        _ => RangeReq::Full,
    };
    let (status, start, len) = match range {
        RangeReq::Full => (StatusCode::OK, 0, f.size),
        RangeReq::Part(s, e) => {
            headers.insert(header::CONTENT_RANGE, hv(&format!("bytes {s}-{e}/{}", f.size)));
            (StatusCode::PARTIAL_CONTENT, s, e - s + 1)
        }
        RangeReq::Unsatisfiable => {
            headers.insert(header::CONTENT_RANGE, hv(&format!("bytes */{}", f.size)));
            headers.remove(header::CONTENT_TYPE);
            return Planned {
                response: (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response(),
                body_bytes: 0,
            };
        }
    };
    headers.insert(header::CONTENT_LENGTH, hv(&len.to_string()));
    if method == Method::HEAD {
        return Planned {
            response: (status, headers, Body::empty()).into_response(),
            body_bytes: 0,
        };
    }
    let body = match open_range(f, start, len).await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(error = %e, "release file unreadable");
            return Planned {
                response: (StatusCode::INTERNAL_SERVER_ERROR, "file unavailable").into_response(),
                body_bytes: 0,
            };
        }
    };
    let mut response = (status, headers, body).into_response();
    // The explicit length above is the source of truth for the streamed body.
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, hv(&len.to_string()));
    Planned {
        response,
        body_bytes: len,
    }
}

async fn open_range(f: &FileRef, start: u64, len: u64) -> std::io::Result<Body> {
    let mut file = tokio::fs::File::open(&f.disk).await?;
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await?;
    }
    Ok(Body::from_stream(ReaderStream::with_capacity(
        file.take(len),
        64 * 1024,
    )))
}

/// A small plain-text response for app and preview origins, where JSON would be wrong for
/// browsers and the SPA must not answer.
pub fn plain(status: StatusCode, text: &'static str) -> Response {
    let mut r = (status, text).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Percent-decode a request path. Returns `None` for invalid UTF-8, an encoded `/`, or any
/// backslash or NUL, which never name a release file. Repeated slashes collapse to one, so a
/// path like `//host/` can never turn into a protocol-relative redirect.
pub fn decode_path(raw: &str) -> Option<String> {
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8().ok()?;
    if decoded.matches('/').count() != raw.matches('/').count() || decoded.contains(['\\', '\0']) {
        return None;
    }
    let mut out = String::with_capacity(decoded.len());
    for c in decoded.chars() {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    Some(out)
}

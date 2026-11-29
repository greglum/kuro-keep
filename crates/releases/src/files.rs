//! One static file response: content type, ETag, conditional GET, HEAD and a single byte range.
//! Bodies stream from disk; media is never loaded whole into memory.

use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::Stream;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::egress::EgressLease;

pub struct FileRef {
    pub disk: PathBuf,
    /// Quoted entity tag, e.g. `"<sha256>"`.
    pub etag: String,
    pub size: u64,
    pub content_type: String,
}

enum PreparedKind {
    Ready(Response),
    Stream {
        status: StatusCode,
        headers: HeaderMap,
        disk: PathBuf,
        start: u64,
        len: u64,
    },
}

/// A prepared file response with the maximum body bytes it can put on the wire.
pub struct Prepared {
    body_bytes: u64,
    kind: PreparedKind,
}

impl Prepared {
    pub fn body_bytes(&self) -> u64 {
        self.body_bytes
    }

    pub async fn into_response(self, lease: Option<EgressLease>) -> Response {
        match self.kind {
            PreparedKind::Ready(response) => response,
            PreparedKind::Stream {
                status,
                headers,
                disk,
                start,
                len,
            } => {
                let body = match open_range(&disk, start, len, lease).await {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::error!(error = %e, "release file unreadable");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "file unavailable").into_response();
                    }
                };
                let mut response = (status, headers, body).into_response();
                // The explicit length above is the source of truth for the streamed body.
                response
                    .headers_mut()
                    .insert(header::CONTENT_LENGTH, hv(&len.to_string()));
                response
            }
        }
    }
}

struct MeteredStream<S> {
    inner: S,
    lease: EgressLease,
}

impl<S> Stream for MeteredStream<S>
where
    S: Stream<Item = std::io::Result<Bytes>> + Unpin,
{
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_next(cx);
        match &poll {
            Poll::Ready(Some(Ok(chunk))) => this.lease.record(chunk.len() as u64),
            Poll::Ready(None | Some(Err(_))) => this.lease.release(),
            Poll::Pending => {}
        }
        poll
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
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

/// RFC 9110 §13.1.5 requires strong ETag comparison for `If-Range`. Missing headers pass; duplicate,
/// non-UTF-8, mismatched, or weak ETags fall back to serving the full representation (`200 OK`).
fn if_range_matches(req: &HeaderMap, etag: &str) -> bool {
    let mut values = req.get_all(header::IF_RANGE).iter();
    let Some(first) = values.next() else {
        return true;
    };
    if values.next().is_some() || etag.starts_with("W/") {
        return false;
    }
    first.to_str().ok().is_some_and(|v| v.trim() == etag)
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

pub fn prepare(method: &Method, req: &HeaderMap, f: &FileRef, cache_control: &str) -> Prepared {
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
        return Prepared {
            body_bytes: 0,
            kind: PreparedKind::Ready((StatusCode::NOT_MODIFIED, headers).into_response()),
        };
    }
    let if_range_ok = if_range_matches(req, &f.etag);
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
            return Prepared {
                body_bytes: 0,
                kind: PreparedKind::Ready((StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response()),
            };
        }
    };
    headers.insert(header::CONTENT_LENGTH, hv(&len.to_string()));
    if method == Method::HEAD {
        return Prepared {
            body_bytes: 0,
            kind: PreparedKind::Ready((status, headers, Body::empty()).into_response()),
        };
    }
    Prepared {
        body_bytes: len,
        kind: PreparedKind::Stream {
            status,
            headers,
            disk: f.disk.clone(),
            start,
            len,
        },
    }
}

async fn open_range(disk: &Path, start: u64, len: u64, lease: Option<EgressLease>) -> std::io::Result<Body> {
    let mut file = tokio::fs::File::open(disk).await?;
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await?;
    }
    let stream = ReaderStream::with_capacity(file.take(len), 64 * 1024);
    match lease {
        Some(lease) => Ok(Body::from_stream(MeteredStream { inner: stream, lease })),
        None => Ok(Body::from_stream(stream)),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn file_ref(etag: &str, size: u64) -> FileRef {
        FileRef {
            disk: PathBuf::from("/nonexistent"),
            etag: etag.to_owned(),
            size,
            content_type: "text/plain; charset=utf-8".to_owned(),
        }
    }

    fn prepared_status(etag: &str, headers: &HeaderMap) -> (StatusCode, u64) {
        let f = file_ref(etag, 100);
        let p = prepare(&Method::HEAD, headers, &f, "no-cache");
        match p.kind {
            PreparedKind::Ready(r) => {
                let len = r
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .expect("content-length");
                (r.status(), len)
            }
            PreparedKind::Stream { status, len, .. } => (status, len),
        }
    }

    #[test]
    fn if_range_enforces_strong_utf8_and_single_header_comparison() {
        let strong = "\"abc\"";
        let weak = "W/\"100-1\"";

        let mut ok = HeaderMap::new();
        ok.insert(header::RANGE, HeaderValue::from_static("bytes=10-19"));
        ok.insert(header::IF_RANGE, HeaderValue::from_static(" \"abc\" "));
        assert_eq!(prepared_status(strong, &ok), (StatusCode::PARTIAL_CONTENT, 10));

        let mut mismatch = HeaderMap::new();
        mismatch.insert(header::RANGE, HeaderValue::from_static("bytes=10-19"));
        mismatch.insert(header::IF_RANGE, HeaderValue::from_static("\"other\""));
        assert_eq!(prepared_status(strong, &mismatch), (StatusCode::OK, 100));

        let mut non_utf8 = HeaderMap::new();
        non_utf8.insert(header::RANGE, HeaderValue::from_static("bytes=10-19"));
        non_utf8.insert(
            header::IF_RANGE,
            HeaderValue::from_bytes(b"\"abc\"\xff").expect("valid raw header bytes"),
        );
        assert_eq!(prepared_status(strong, &non_utf8), (StatusCode::OK, 100));

        let mut duplicate = HeaderMap::new();
        duplicate.insert(header::RANGE, HeaderValue::from_static("bytes=10-19"));
        duplicate.append(header::IF_RANGE, HeaderValue::from_static("\"abc\""));
        duplicate.append(header::IF_RANGE, HeaderValue::from_static("\"abc\""));
        assert_eq!(prepared_status(strong, &duplicate), (StatusCode::OK, 100));

        let mut weak_req = HeaderMap::new();
        weak_req.insert(header::RANGE, HeaderValue::from_static("bytes=10-19"));
        weak_req.insert(header::IF_RANGE, HeaderValue::from_static("W/\"100-1\""));
        assert_eq!(prepared_status(weak, &weak_req), (StatusCode::OK, 100));

        let mut weak_tag_no_if_range = HeaderMap::new();
        weak_tag_no_if_range.insert(header::RANGE, HeaderValue::from_static("bytes=10-19"));
        assert_eq!(
            prepared_status(weak, &weak_tag_no_if_range),
            (StatusCode::PARTIAL_CONTENT, 10)
        );

        let mut weak_if_range_on_strong = HeaderMap::new();
        weak_if_range_on_strong.insert(header::RANGE, HeaderValue::from_static("bytes=10-19"));
        weak_if_range_on_strong.insert(header::IF_RANGE, HeaderValue::from_static("W/\"abc\""));
        assert_eq!(
            prepared_status(strong, &weak_if_range_on_strong),
            (StatusCode::OK, 100)
        );
    }
}

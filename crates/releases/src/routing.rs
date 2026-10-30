//! Manifest routing for one release, steps 2 to 5 of the serving order in docs/ARCHITECTURE.md:
//! redirects, the trailing-slash rule, rewrites and `/` to the entry, stable paths, then the
//! dot-path 404 or the extensionless SPA fallback. Files resolve only through the manifest.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::manifest::{Manifest, Segment, TrailingSlash, segment};

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Redirect {
        location: String,
        status: u16,
    },
    /// A manifest file key.
    File(String),
    Missing,
}

/// Match `/a/<name>/c` against a decoded path; parameters match exactly one non-empty segment.
fn matches<'p>(pattern: &'p str, path: &str) -> Option<Vec<(&'p str, String)>> {
    let mut pat = pattern.strip_prefix('/')?.split('/');
    let mut segs = path.strip_prefix('/')?.split('/');
    let mut params = Vec::new();
    loop {
        match (pat.next(), segs.next()) {
            (None, None) => return Some(params),
            (Some(p), Some(s)) => match segment(p) {
                Segment::Literal(l) if l == s => {}
                Segment::Param(n) if !s.is_empty() => params.push((n, s.to_owned())),
                _ => return None,
            },
            _ => return None,
        }
    }
}

fn substitute(target: &str, params: &[(&str, String)], encode: bool) -> String {
    let mut out = target.to_owned();
    for (name, value) in params {
        let v = if encode {
            encode_segment(value)
        } else {
            value.clone()
        };
        out = out.replace(&format!("<{name}>"), &v);
    }
    out
}

/// Unreserved characters stay; everything else is percent-encoded in a `Location` segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn encode_segment(s: &str) -> String {
    utf8_percent_encode(s, SEGMENT).to_string()
}

/// A redirect must stay on this origin: never `//host` or `/\host`.
fn same_origin(location: String) -> String {
    if location.starts_with("//") || location.starts_with("/\\") || !location.starts_with('/') {
        "/".to_owned()
    } else {
        location
    }
}

fn with_query(location: String, query: Option<&str>) -> String {
    match query {
        Some(q) if !q.is_empty() => format!("{location}?{q}"),
        _ => location,
    }
}

pub fn resolve(m: &Manifest, path: &str, query: Option<&str>) -> Route {
    let r = &m.routing;
    for rd in &r.redirects {
        if let Some(params) = matches(&rd.from, path) {
            return Route::Redirect {
                location: with_query(same_origin(substitute(&rd.to, &params, true)), query),
                status: rd.status,
            };
        }
    }
    if r.trailing_slash == TrailingSlash::RedirectStrip && path.len() > 1 && path.ends_with('/') {
        // Encode each segment again so a decoded path cannot inject header bytes.
        let location = path
            .trim_end_matches('/')
            .split('/')
            .map(encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        return Route::Redirect {
            location: with_query(same_origin(location), query),
            status: 301,
        };
    }
    for rw in &r.rewrites {
        if let Some(params) = matches(&rw.from, path) {
            let key = substitute(&rw.to, &params, false);
            return if m.files.contains_key(&key) {
                Route::File(key)
            } else {
                Route::Missing
            };
        }
    }
    if path == "/" {
        return Route::File(m.entry.clone());
    }
    let key = &path[1..];
    for s in &m.stable_paths {
        let hit = if s.ends_with('/') {
            key.starts_with(s.as_str())
        } else {
            key == s
        };
        if hit && m.files.contains_key(key) {
            return Route::File(key.to_owned());
        }
    }
    let last = path.rsplit('/').next().unwrap_or("");
    if last.contains('.') {
        return Route::Missing;
    }
    match &r.spa_fallback {
        Some(spa) => Route::File(spa.clone()),
        None => Route::Missing,
    }
}

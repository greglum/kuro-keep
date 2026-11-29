//! Manifest routing for one release, steps 2 to 5 of the serving order in docs/RELEASES.md:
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
    let mut out = String::with_capacity(target.len());
    let mut rest = target;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let token = &after[..end];
        if let Some(nested) = token.find('<') {
            out.push_str(&rest[start..start + 1 + nested]);
            rest = &after[nested..];
            continue;
        }
        if let Some((_, value)) = params.iter().find(|(name, _)| *name == token) {
            if encode {
                out.push_str(&encode_segment(value));
            } else {
                out.push_str(value);
            }
        } else {
            out.push_str(&rest[start..start + 1 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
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
    let Some(q) = query.filter(|q| !q.is_empty()) else {
        return location;
    };
    let q = q.trim_start_matches('&');
    if q.is_empty() {
        return location;
    }
    let (base, frag) = match location.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (location.as_str(), None),
    };
    let mut out = if let Some((path, existing)) = base.split_once('?') {
        let existing = existing.trim_end_matches('&');
        if existing.is_empty() {
            format!("{path}?{q}")
        } else {
            format!("{path}?{existing}&{q}")
        }
    } else {
        format!("{base}?{q}")
    };
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::manifest::{FileEntry, Redirect, Rewrite, Routing};

    fn test_manifest(redirects: Vec<Redirect>, rewrites: Vec<Rewrite>) -> Manifest {
        let entry = FileEntry {
            sha256: "a".repeat(64),
            size: 1,
        };
        let files = BTreeMap::from([
            ("index.html".to_owned(), entry.clone()),
            ("pages/<b>/secret.html".to_owned(), entry.clone()),
            ("pages/secret/secret.html".to_owned(), entry),
        ]);
        Manifest {
            schema: 1,
            app: "app".to_owned(),
            release: "r1".to_owned(),
            base: "/_r/r1/".to_owned(),
            entry: "index.html".to_owned(),
            files,
            routing: Routing {
                redirects,
                rewrites,
                trailing_slash: TrailingSlash::Preserve,
                spa_fallback: None,
            },
            stable_paths: Vec::new(),
            cache: Vec::new(),
            cross_origin_resource: Vec::new(),
        }
    }

    #[test]
    fn with_query_handles_existing_query_delimiters_and_fragments() {
        assert_eq!(with_query("/search".into(), Some("utm=1")), "/search?utm=1");
        assert_eq!(
            with_query("/search?tab=docs".into(), Some("utm=1")),
            "/search?tab=docs&utm=1"
        );
        assert_eq!(with_query("/search?".into(), Some("utm=1")), "/search?utm=1");
        assert_eq!(with_query("/search?&".into(), Some("utm=1")), "/search?utm=1");
        assert_eq!(
            with_query("/search?tab=docs&".into(), Some("utm=1")),
            "/search?tab=docs&utm=1"
        );
        assert_eq!(
            with_query("/search?tab=docs".into(), Some("&utm=1")),
            "/search?tab=docs&utm=1"
        );
        assert_eq!(
            with_query("/search#top".into(), Some("utm=1")),
            "/search?utm=1#top"
        );
        assert_eq!(
            with_query("/search?tab=docs#top".into(), Some("utm=1")),
            "/search?tab=docs&utm=1#top"
        );
        assert_eq!(
            with_query("/search?#top".into(), Some("utm=1")),
            "/search?utm=1#top"
        );
        assert_eq!(
            with_query("/search?tab=docs&#top".into(), Some("utm=1")),
            "/search?tab=docs&utm=1#top"
        );
        assert_eq!(with_query("/search?tab=docs".into(), None), "/search?tab=docs");
        assert_eq!(
            with_query("/search?tab=docs".into(), Some("")),
            "/search?tab=docs"
        );
        assert_eq!(
            with_query("/search?tab=docs".into(), Some("&")),
            "/search?tab=docs"
        );
    }

    #[test]
    fn substitute_replaces_tokens_in_a_single_pass() {
        let params = [("a", "<b>".to_owned()), ("b", "secret".to_owned())];
        assert_eq!(
            substitute("pages/<a>/<b>.html", &params, false),
            "pages/<b>/secret.html"
        );
        assert_eq!(
            substitute("pages/<b>/<a>.html", &params, false),
            "pages/secret/<b>.html"
        );
        assert_eq!(
            substitute("<<name>>", &[("name", "ok".to_owned())], false),
            "<ok>"
        );
        assert_eq!(substitute("/<a>/<b>", &params, true), "/%3Cb%3E/secret");
    }

    #[test]
    fn resolve_applies_query_and_single_pass_params_end_to_end() {
        let m = test_manifest(
            vec![Redirect {
                from: "/old/<q>".to_owned(),
                to: "/search?tab=docs&q=<q>".to_owned(),
                status: 301,
            }],
            vec![Rewrite {
                from: "/docs/<a>/<b>".to_owned(),
                to: "pages/<a>/<b>.html".to_owned(),
            }],
        );
        assert_eq!(
            resolve(&m, "/old/rust", Some("utm=1")),
            Route::Redirect {
                location: "/search?tab=docs&q=rust&utm=1".to_owned(),
                status: 301,
            }
        );
        assert_eq!(
            resolve(&m, "/docs/<b>/secret", None),
            Route::File("pages/<b>/secret.html".to_owned())
        );
    }
}

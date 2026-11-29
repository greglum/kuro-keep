//! Release manifest schema (docs/RELEASES.md) and its validation. Every check here
//! runs before a release can be validated; serving trusts only manifests that passed it.

use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    marker::PhantomData,
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, SeqAccess, Visitor},
};

pub const MANIFEST_FILE: &str = "manifest.json";
/// Largest `manifest.json` accepted (8 MiB). Leaves headroom for apps near `upload_max_files`
/// (25,000) while keeping the parsed manifest bounded in memory.
pub const MAX_MANIFEST_BYTES: u64 = 8 << 20;
/// Most entries in each of `routing.redirects`, `routing.rewrites` and `stable_paths`, and in
/// redirects and rewrites together.
const MAX_RULES: usize = 2_000;
/// Most entries in `cache` and in `cross_origin_resource`. Both are scanned per request.
const MAX_SMALL_LIST: usize = 256;
const MAX_HEADER_VALUE: usize = 256;
/// Longest route `from` pattern or redirect `to` target, in bytes.
const MAX_ROUTE_PATTERN: usize = 512;
/// Most `<param>` placeholder occurrences in a single redirect or rewrite target.
const MAX_TARGET_PARAMS: usize = 16;

/// A list that stops deserializing at its cap, so an oversized list is refused before it is
/// built rather than counted after.
struct Bounded<T> {
    field: &'static str,
    max: usize,
    item: PhantomData<T>,
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for Bounded<T> {
    type Value = Vec<T>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "a list of at most {} items", self.max)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
        let mut out = Vec::new();
        while let Some(item) = seq.next_element()? {
            if out.len() == self.max {
                return Err(de::Error::custom(format!(
                    "{} has more than {} entries",
                    self.field, self.max
                )));
            }
            out.push(item);
        }
        Ok(out)
    }
}

fn bounded<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
    field: &'static str,
    max: usize,
) -> Result<Vec<T>, D::Error> {
    d.deserialize_seq(Bounded {
        field,
        max,
        item: PhantomData,
    })
}

fn redirects<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Redirect>, D::Error> {
    bounded(d, "routing.redirects", MAX_RULES)
}

fn rewrites<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Rewrite>, D::Error> {
    bounded(d, "routing.rewrites", MAX_RULES)
}

fn stable_paths<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    bounded(d, "stable_paths", MAX_RULES)
}

fn cache_rules<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<CacheRule>, D::Error> {
    bounded(d, "cache", MAX_SMALL_LIST)
}

fn cross_origin<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    bounded(d, "cross_origin_resource", MAX_SMALL_LIST)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub app: String,
    pub release: String,
    pub base: String,
    pub entry: String,
    pub files: BTreeMap<String, FileEntry>,
    #[serde(default)]
    pub routing: Routing,
    #[serde(default, deserialize_with = "stable_paths")]
    pub stable_paths: Vec<String>,
    #[serde(default, deserialize_with = "cache_rules")]
    pub cache: Vec<CacheRule>,
    #[serde(default, deserialize_with = "cross_origin")]
    pub cross_origin_resource: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    #[serde(default, deserialize_with = "redirects")]
    pub redirects: Vec<Redirect>,
    #[serde(default, deserialize_with = "rewrites")]
    pub rewrites: Vec<Rewrite>,
    #[serde(default)]
    pub trailing_slash: TrailingSlash,
    #[serde(default)]
    pub spa_fallback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Redirect {
    pub from: String,
    pub to: String,
    pub status: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rewrite {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrailingSlash {
    #[default]
    Preserve,
    RedirectStrip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheRule {
    pub prefix: String,
    pub cache_control: String,
}

pub fn valid_release_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// A relative file key: `/`-separated, no empty, `.` or `..` segments, no backslash or control
/// characters, within the configured length.
pub fn valid_rel_path(p: &str, max_len: usize) -> bool {
    !p.is_empty()
        && p.len() <= max_len
        && !p.starts_with('/')
        && !p.chars().any(|c| c == '\\' || c.is_control())
        // 255 bytes is the per-name limit of common filesystems; a longer name would fail at
        // extraction as a write error instead of an archive rejection.
        && p.split('/').all(|s| !s.is_empty() && s != "." && s != ".." && s.len() <= MAX_NAME_BYTES)
}

/// Longest single path component, in bytes.
const MAX_NAME_BYTES: usize = 255;

/// A route pattern segment: a literal or a `<name>` parameter matching one segment.
#[derive(Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    Literal(&'a str),
    Param(&'a str),
}

pub fn segment(s: &str) -> Segment<'_> {
    match s.strip_prefix('<').and_then(|r| r.strip_suffix('>')) {
        Some(name) => Segment::Param(name),
        None => Segment::Literal(s),
    }
}

fn valid_param_name(n: &str) -> bool {
    let mut c = n.chars();
    c.next().is_some_and(|f| f.is_ascii_lowercase())
        && c.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '_')
}

fn printable_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x21..0x7f).contains(&b))
}

/// Parameter names declared in a `from` pattern, or an error.
fn pattern_params(from: &str) -> Result<Vec<&str>, String> {
    if !from.starts_with('/')
        || from.starts_with("//")
        || !printable_ascii(from)
        || from.len() > MAX_ROUTE_PATTERN
    {
        return Err(format!("route pattern {from:?} must be an absolute path"));
    }
    let mut names = Vec::new();
    for seg in from[1..].split('/') {
        match segment(seg) {
            Segment::Param(n) if valid_param_name(n) && !names.contains(&n) => names.push(n),
            Segment::Param(_) => return Err(format!("route pattern {from:?} has a bad parameter")),
            Segment::Literal(l) if l.contains(['<', '>', '?', '#']) || l == ".." => {
                return Err(format!("route pattern {from:?} has a bad segment"));
            }
            Segment::Literal(_) => {}
        }
    }
    Ok(names)
}

/// Parameters a target uses; each must be declared by the pattern, and total placeholder
/// occurrences are bounded to prevent multi-megabyte template expansion.
fn target_params_ok(to: &str, declared: &[&str]) -> bool {
    let mut rest = to;
    let mut count = 0usize;
    while let Some(start) = rest.find('<') {
        if count >= MAX_TARGET_PARAMS {
            return false;
        }
        let Some(end) = rest[start..].find('>') else {
            return false;
        };
        if !declared.contains(&&rest[start + 1..start + end]) {
            return false;
        }
        count += 1;
        rest = &rest[start + end + 1..];
    }
    !rest.contains('>')
}

impl Manifest {
    /// Validate the manifest itself against the app it was uploaded for. File presence and
    /// digests are compared against the archive separately (`archive.rs`).
    pub fn validate(&self, app: &str, max_path_len: usize) -> Result<(), String> {
        if self.schema != 1 {
            return Err("manifest schema must be 1".into());
        }
        if self.app != app {
            return Err("manifest app does not match the upload path".into());
        }
        if !valid_release_id(&self.release) {
            return Err("release id must match ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$".into());
        }
        if self.base != format!("/_r/{}/", self.release) {
            return Err("base must be /_r/<release>/".into());
        }
        for (path, f) in &self.files {
            if !valid_rel_path(path, max_path_len) || path == MANIFEST_FILE {
                return Err(format!("invalid file path {path:?}"));
            }
            let hex_ok = f.sha256.len() == 64
                && f.sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !hex_ok {
                return Err(format!("file {path:?} needs a lowercase sha256 digest"));
            }
        }
        let has = |p: &str| self.files.contains_key(p);
        if !has(&self.entry) {
            return Err("entry must name a file in the release".into());
        }
        let r = &self.routing;
        if r.redirects.len() + r.rewrites.len() > MAX_RULES || self.stable_paths.len() > MAX_RULES {
            return Err(format!(
                "routing.redirects and routing.rewrites together, and stable_paths, allow at most {MAX_RULES} entries"
            ));
        }
        if self.cache.len() > MAX_SMALL_LIST || self.cross_origin_resource.len() > MAX_SMALL_LIST {
            return Err(format!(
                "cache and cross_origin_resource allow at most {MAX_SMALL_LIST} entries each"
            ));
        }
        if let Some(spa) = &r.spa_fallback
            && !has(spa)
        {
            return Err("spa_fallback must name a file in the release".into());
        }
        for rd in &r.redirects {
            let declared = pattern_params(&rd.from)?;
            let to_ok = rd.to.starts_with('/')
                && !rd.to.starts_with("//")
                && rd.to.len() <= MAX_ROUTE_PATTERN
                && printable_ascii(&rd.to)
                && !rd.to.contains(['#', '\\'])
                && target_params_ok(&rd.to, &declared);
            if !to_ok {
                return Err(format!("redirect target {:?} must be a same-origin path", rd.to));
            }
            if ![301, 302, 307, 308].contains(&rd.status) {
                return Err("redirect status must be 301, 302, 307 or 308".into());
            }
        }
        for rw in &r.rewrites {
            let declared = pattern_params(&rw.from)?;
            if !target_params_ok(&rw.to, &declared) {
                return Err(format!("rewrite target {:?} uses an undeclared parameter", rw.to));
            }
            if rw.to.contains('<') {
                let sample = rw.to.replace(['<', '>'], "x");
                if !valid_rel_path(&sample, max_path_len) {
                    return Err(format!("rewrite target {:?} is not a relative file path", rw.to));
                }
            } else if !has(&rw.to) {
                return Err(format!("rewrite target {:?} is not a file in the release", rw.to));
            }
        }
        let mut seen = HashSet::new();
        for s in &self.stable_paths {
            let ok = match s.strip_suffix('/') {
                Some(dir) => valid_rel_path(dir, max_path_len),
                None => has(s),
            };
            if !ok || !seen.insert(s) {
                return Err(format!(
                    "stable path {s:?} must be a release file or a directory prefix"
                ));
            }
        }
        for c in &self.cache {
            let prefix_ok = c.prefix.strip_suffix('/').map_or_else(
                || valid_rel_path(&c.prefix, max_path_len),
                |d| valid_rel_path(d, max_path_len),
            );
            let value_ok = !c.cache_control.is_empty()
                && c.cache_control.len() <= MAX_HEADER_VALUE
                && c.cache_control.bytes().all(|b| (0x20..0x7f).contains(&b));
            if !prefix_ok || !value_ok {
                return Err(format!("cache rule for {:?} is malformed", c.prefix));
            }
        }
        for f in &self.cross_origin_resource {
            if !has(f) {
                return Err(format!(
                    "cross_origin_resource {f:?} is not a file in the release"
                ));
            }
        }
        Ok(())
    }

    /// Cache-Control from the first manifest cache rule whose prefix matches.
    pub fn cache_for(&self, key: &str) -> Option<&str> {
        self.cache
            .iter()
            .find(|c| key.starts_with(&c.prefix))
            .map(|c| c.cache_control.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_manifest(redirects: Vec<Redirect>, rewrites: Vec<Rewrite>) -> Manifest {
        let entry = FileEntry {
            sha256: "a".repeat(64),
            size: 1,
        };
        Manifest {
            schema: 1,
            app: "app".to_owned(),
            release: "r1".to_owned(),
            base: "/_r/r1/".to_owned(),
            entry: "index.html".to_owned(),
            files: BTreeMap::from([("index.html".to_owned(), entry)]),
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
    fn redirect_target_enforces_max_route_pattern_length() {
        let exact = format!("/{}", "a".repeat(MAX_ROUTE_PATTERN - 1));
        assert_eq!(exact.len(), MAX_ROUTE_PATTERN);
        let ok = base_manifest(
            vec![Redirect {
                from: "/old".to_owned(),
                to: exact,
                status: 301,
            }],
            Vec::new(),
        );
        ok.validate("app", 512)
            .expect("redirect target at exact MAX_ROUTE_PATTERN should pass");

        let too_long = format!("/{}", "a".repeat(MAX_ROUTE_PATTERN));
        assert_eq!(too_long.len(), MAX_ROUTE_PATTERN + 1);
        let bad = base_manifest(
            vec![Redirect {
                from: "/old".to_owned(),
                to: too_long,
                status: 301,
            }],
            Vec::new(),
        );
        let err = bad
            .validate("app", 512)
            .expect_err("redirect target over MAX_ROUTE_PATTERN must fail");
        assert!(err.contains("same-origin path"), "unexpected error: {err}");
    }

    #[test]
    fn redirect_and_rewrite_targets_cap_placeholder_repetitions() {
        let reuse_with_query = base_manifest(
            vec![Redirect {
                from: "/items/<id>".to_owned(),
                to: "/v2/<id>?ref=<id>".to_owned(),
                status: 302,
            }],
            Vec::new(),
        );
        reuse_with_query
            .validate("app", 512)
            .expect("redirect reusing <id> twice with query string should pass");

        let at_cap = base_manifest(
            vec![Redirect {
                from: "/items/<id>".to_owned(),
                to: "/<id>".repeat(MAX_TARGET_PARAMS),
                status: 301,
            }],
            Vec::new(),
        );
        at_cap
            .validate("app", 512)
            .expect("redirect with MAX_TARGET_PARAMS placeholders should pass");

        let over_cap = base_manifest(
            vec![Redirect {
                from: "/items/<id>".to_owned(),
                to: "/<id>".repeat(MAX_TARGET_PARAMS + 1),
                status: 301,
            }],
            Vec::new(),
        );
        let err = over_cap
            .validate("app", 512)
            .expect_err("redirect with 17 placeholders must fail");
        assert!(err.contains("same-origin path"), "unexpected error: {err}");

        let rewrite_over_cap = base_manifest(
            Vec::new(),
            vec![Rewrite {
                from: "/items/<id>".to_owned(),
                to: format!("{}.html", "/<id>".repeat(MAX_TARGET_PARAMS + 1))[1..].to_owned(),
            }],
        );
        let err = rewrite_over_cap
            .validate("app", 512)
            .expect_err("rewrite with 17 placeholders must fail");
        assert!(err.contains("parameter"), "unexpected error: {err}");
    }
}

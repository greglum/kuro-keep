//! Release manifest schema (docs/ARCHITECTURE.md, Releases) and its validation. Every check here
//! runs before a release can be validated; serving trusts only manifests that passed it.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

pub const MANIFEST_FILE: &str = "manifest.json";
const MAX_RULES: usize = 2_000;
const MAX_HEADER_VALUE: usize = 256;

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
    #[serde(default)]
    pub stable_paths: Vec<String>,
    #[serde(default)]
    pub cache: Vec<CacheRule>,
    #[serde(default)]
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
    #[serde(default)]
    pub redirects: Vec<Redirect>,
    #[serde(default)]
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
        && p.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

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
    if !from.starts_with('/') || from.starts_with("//") || !printable_ascii(from) || from.len() > 512 {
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

/// Parameters a target uses; each must be declared by the pattern.
fn target_params_ok(to: &str, declared: &[&str]) -> bool {
    let mut rest = to;
    while let Some(start) = rest.find('<') {
        let Some(end) = rest[start..].find('>') else {
            return false;
        };
        if !declared.contains(&&rest[start + 1..start + end]) {
            return false;
        }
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
            return Err("too many routing rules".into());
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

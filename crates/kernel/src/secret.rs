//! Secret references. Configuration and the database store only `env:NAME` or `file:/path`;
//! the value is read when a client is built and never printed.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum SecretRef {
    Env(String),
    File(String),
}

impl TryFrom<String> for SecretRef {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if let Some(name) = s.strip_prefix("env:")
            && !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Ok(Self::Env(name.into()));
        }
        if let Some(path) = s.strip_prefix("file:")
            && path.starts_with('/')
            && !path.contains("..")
        {
            return Ok(Self::File(path.into()));
        }
        Err("secret references must be env:NAME or file:/absolute/path".into())
    }
}

impl From<SecretRef> for String {
    fn from(r: SecretRef) -> String {
        match r {
            SecretRef::Env(n) => format!("env:{n}"),
            SecretRef::File(p) => format!("file:{p}"),
        }
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from(self.clone()))
    }
}

/// A resolved secret value. `Debug` and `Display` never show it.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// Wrap a value read under a caller's own rules (connection credentials).
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

#[derive(Debug, thiserror::Error)]
#[error("secret reference {0:?} is unavailable")]
pub struct SecretUnavailable(pub SecretRef);

/// The largest secret file read, here and for connection credentials. A database URL or
/// client secret is far smaller.
pub const MAX_FILE_BYTES: u64 = 16 * 1024;

/// A read value with its trailing line ending removed, or `None` when nothing is left. Every
/// secret reader (here and `resources::connection::secrets`) uses this one rule.
pub fn trimmed(value: &str) -> Option<&str> {
    Some(value.trim_end_matches(['\n', '\r'])).filter(|v| !v.is_empty())
}

/// A regular file of at most `MAX_FILE_BYTES`, checked before opening and again on the open
/// handle, so `/dev/zero`, a FIFO or a directory is refused rather than read without end or
/// waited on. Symlinks are followed: Docker and Kubernetes secret mounts can be links.
fn read_small_file(path: &str) -> Option<String> {
    use std::io::Read;
    let small_regular = |m: &std::fs::Metadata| m.is_file() && m.len() <= MAX_FILE_BYTES;
    if !small_regular(&std::fs::metadata(path).ok()?) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    if !small_regular(&file.metadata().ok()?) {
        return None;
    }
    let mut value = String::new();
    file.take(MAX_FILE_BYTES + 1).read_to_string(&mut value).ok()?;
    (value.len() as u64 <= MAX_FILE_BYTES).then_some(value)
}

fn directional_env_candidates(name: &str) -> Vec<String> {
    if let Some(rest) = name.strip_prefix("KUROGATE_")
        && !rest.is_empty()
    {
        return vec![
            name.to_owned(),
            format!("MW_{rest}"),
            format!("MIDDLEWARE_{rest}"),
        ];
    }
    vec![name.to_owned()]
}

fn host_env_candidates(name: &str) -> Vec<String> {
    const TABLE: &[(&str, [&str; 2])] = &[
        ("KUROGATE_", ["MW_", "MIDDLEWARE_"]),
        ("MW_", ["KUROGATE_", "MIDDLEWARE_"]),
        ("MIDDLEWARE_", ["KUROGATE_", "MW_"]),
    ];
    for (prefix, alts) in TABLE {
        if let Some(rest) = name.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return vec![
                name.to_owned(),
                format!("{}{rest}", alts[0]),
                format!("{}{rest}", alts[1]),
            ];
        }
    }
    vec![name.to_owned()]
}

fn resolve_with_candidates(
    r: &SecretRef,
    candidates: &[String],
    mut lookup: impl FnMut(&str) -> Result<String, std::env::VarError>,
) -> Result<Secret, SecretUnavailable> {
    let value = match r {
        SecretRef::Env(_) => {
            let mut found = None;
            for name in candidates {
                match lookup(name) {
                    Ok(v) => {
                        found = Some(v);
                        break;
                    }
                    Err(std::env::VarError::NotPresent) => continue,
                    Err(std::env::VarError::NotUnicode(_)) => break,
                }
            }
            found
        }
        SecretRef::File(p) => read_small_file(p),
    };
    value
        .as_deref()
        .and_then(trimmed)
        .map(|v| Secret(v.to_owned()))
        .ok_or_else(|| SecretUnavailable(r.clone()))
}

impl SecretRef {
    /// Blocking but bounded (an environment lookup or one small file read). Async code calls
    /// `resolve_blocking_pool`, which runs this on the blocking pool.
    pub fn resolve(&self) -> Result<Secret, SecretUnavailable> {
        self.resolve_with(|k| std::env::var(k))
    }

    /// Resolve a secret using `lookup`, applying directional fallback only for `KUROGATE_*`
    /// references (`KUROGATE_<X>` -> `MW_<X>` -> `MIDDLEWARE_<X>`). `MW_*` references never fall
    /// back so resource scoping remains isolated. Explicit empty primary values fail closed.
    pub fn resolve_with(
        &self,
        lookup: impl FnMut(&str) -> Result<String, std::env::VarError>,
    ) -> Result<Secret, SecretUnavailable> {
        let candidates = match self {
            Self::Env(n) => directional_env_candidates(n),
            Self::File(_) => Vec::new(),
        };
        resolve_with_candidates(self, &candidates, lookup)
    }

    /// `resolve` on Tokio's blocking pool, so a slow file system never stalls a runtime worker.
    pub async fn resolve_blocking_pool(&self) -> Result<Secret, SecretUnavailable> {
        let r = self.clone();
        tokio::task::spawn_blocking(move || r.resolve())
            .await
            .unwrap_or_else(|_| Err(SecretUnavailable(self.clone())))
    }

    /// Host-level config secret resolution across `KUROGATE_*`, `MW_*`, and `MIDDLEWARE_*`
    /// compatibility aliases. Never use this for scoped resource or connection secrets.
    pub fn resolve_host(&self) -> Result<Secret, SecretUnavailable> {
        self.resolve_host_with(|k| std::env::var(k))
    }

    /// Injectable-lookup variant of [`Self::resolve_host`] for unit tests.
    pub fn resolve_host_with(
        &self,
        lookup: impl FnMut(&str) -> Result<String, std::env::VarError>,
    ) -> Result<Secret, SecretUnavailable> {
        let candidates = match self {
            Self::Env(n) => host_env_candidates(n),
            Self::File(_) => Vec::new(),
        };
        resolve_with_candidates(self, &candidates, lookup)
    }

    /// `resolve_host` on Tokio's blocking pool.
    pub async fn resolve_host_blocking_pool(&self) -> Result<Secret, SecretUnavailable> {
        let r = self.clone();
        tokio::task::spawn_blocking(move || r.resolve_host())
            .await
            .unwrap_or_else(|_| Err(SecretUnavailable(self.clone())))
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, env::VarError};

    use super::*;

    fn env_ref(name: &str) -> SecretRef {
        SecretRef::try_from(format!("env:{name}")).expect("env ref")
    }

    fn lookup_from(map: &[(&str, &str)]) -> impl FnMut(&str) -> Result<String, VarError> {
        let table: HashMap<String, String> = map
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| table.get(k).cloned().ok_or(VarError::NotPresent)
    }

    #[test]
    fn device_and_directory_files_are_refused_without_reading() {
        for path in ["file:/dev/zero", "file:/dev/urandom", "file:/"] {
            let r = SecretRef::try_from(path.to_owned()).expect("ref");
            assert!(r.resolve().is_err(), "{path}");
        }
    }

    #[test]
    fn resolve_with_is_directional_and_fails_closed_on_empty_primary() {
        let kuro = env_ref("KUROGATE_DB_URL");
        for (vars, want) in [
            (
                vec![
                    ("KUROGATE_DB_URL", "postgres://primary\n"),
                    ("MW_DB_URL", "postgres://compat"),
                ],
                Some("postgres://primary"),
            ),
            (
                vec![
                    ("MW_DB_URL", "postgres://compat"),
                    ("MIDDLEWARE_DB_URL", "postgres://legacy"),
                ],
                Some("postgres://compat"),
            ),
            (
                vec![("MIDDLEWARE_DB_URL", "postgres://legacy")],
                Some("postgres://legacy"),
            ),
            (
                vec![("KUROGATE_DB_URL", ""), ("MW_DB_URL", "postgres://compat")],
                None,
            ),
            (
                vec![("MW_DB_URL", "\n"), ("MIDDLEWARE_DB_URL", "postgres://legacy")],
                None,
            ),
        ] {
            let got = kuro.resolve_with(lookup_from(&vars));
            assert_eq!(got.as_ref().ok().map(Secret::expose), want, "{vars:?}");
        }

        // Strict sandbox: env:MW_* never falls back to KUROGATE_* or MIDDLEWARE_*.
        let mw = env_ref("MW_FACTS_READER_URL");
        assert!(
            mw.resolve_with(lookup_from(&[
                ("KUROGATE_FACTS_READER_URL", "postgres://kuro"),
                ("MIDDLEWARE_FACTS_READER_URL", "postgres://legacy"),
            ]))
            .is_err()
        );
        assert_eq!(
            mw.resolve_with(lookup_from(&[("MW_FACTS_READER_URL", "postgres://mw")]))
                .expect("exact mw")
                .expose(),
            "postgres://mw"
        );
    }

    #[test]
    fn resolve_host_with_supports_bidirectional_host_aliases_and_fails_closed_on_empty() {
        for (ref_name, vars, want) in [
            (
                "MW_DATABASE_URL",
                vec![
                    ("KUROGATE_DATABASE_URL", "postgres://kuro"),
                    ("MIDDLEWARE_DATABASE_URL", "postgres://legacy"),
                ],
                Some("postgres://kuro"),
            ),
            (
                "MW_DATABASE_URL",
                vec![("MIDDLEWARE_DATABASE_URL", "postgres://legacy")],
                Some("postgres://legacy"),
            ),
            (
                "MIDDLEWARE_DATABASE_URL",
                vec![
                    ("KUROGATE_DATABASE_URL", "postgres://kuro"),
                    ("MW_DATABASE_URL", "postgres://mw"),
                ],
                Some("postgres://kuro"),
            ),
            (
                "MIDDLEWARE_DATABASE_URL",
                vec![("MW_DATABASE_URL", "postgres://mw")],
                Some("postgres://mw"),
            ),
            (
                "MIDDLEWARE_DATABASE_URL",
                vec![
                    ("MIDDLEWARE_DATABASE_URL", ""),
                    ("KUROGATE_DATABASE_URL", "postgres://kuro"),
                ],
                None,
            ),
        ] {
            let got = env_ref(ref_name).resolve_host_with(lookup_from(&vars));
            assert_eq!(got.as_ref().ok().map(Secret::expose), want, "{ref_name} {vars:?}");
        }
    }
}

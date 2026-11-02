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

impl SecretRef {
    /// Blocking but bounded (an environment lookup or one small file read). Async code calls
    /// `resolve_blocking_pool`, which runs this on the blocking pool.
    pub fn resolve(&self) -> Result<Secret, SecretUnavailable> {
        let value = match self {
            Self::Env(n) => std::env::var(n).ok(),
            Self::File(p) => read_small_file(p),
        };
        value
            .as_deref()
            .and_then(trimmed)
            .map(|v| Secret(v.to_owned()))
            .ok_or_else(|| SecretUnavailable(self.clone()))
    }

    /// `resolve` on Tokio's blocking pool, so a slow file system never stalls a runtime worker.
    pub async fn resolve_blocking_pool(&self) -> Result<Secret, SecretUnavailable> {
        let r = self.clone();
        tokio::task::spawn_blocking(move || r.resolve())
            .await
            .unwrap_or_else(|_| Err(SecretUnavailable(self.clone())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_and_directory_files_are_refused_without_reading() {
        for path in ["file:/dev/zero", "file:/dev/urandom", "file:/"] {
            let r = SecretRef::try_from(path.to_owned()).expect("ref");
            assert!(r.resolve().is_err(), "{path}");
        }
    }
}

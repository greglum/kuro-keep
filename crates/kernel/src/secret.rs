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

impl SecretRef {
    pub fn resolve(&self) -> Result<Secret, SecretUnavailable> {
        let value = match self {
            Self::Env(n) => std::env::var(n).ok(),
            Self::File(p) => std::fs::read_to_string(p).ok(),
        };
        value
            .map(|v| v.trim_end_matches(['\n', '\r']).to_owned())
            .filter(|v| !v.is_empty())
            .map(Secret)
            .ok_or_else(|| SecretUnavailable(self.clone()))
    }
}

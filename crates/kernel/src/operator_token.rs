//! Scoped operator access tokens (`kko_...`): scope enum, session authentication mode,
//! and raw token format parsing.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Scopes granted to an operator bearer token (`kko_...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, utoipa::ToSchema)]
#[sqlx(type_name = "text")]
pub enum OperatorScope {
    #[serde(rename = "admin.read")]
    #[sqlx(rename = "admin.read")]
    AdminRead,
    #[serde(rename = "metrics.scrape")]
    #[sqlx(rename = "metrics.scrape")]
    MetricsScrape,
    #[serde(rename = "releases.publish")]
    #[sqlx(rename = "releases.publish")]
    ReleasesPublish,
    #[serde(rename = "admin.ops")]
    #[sqlx(rename = "admin.ops")]
    AdminOps,
}

impl OperatorScope {
    pub const ALL: [Self; 4] = [
        Self::AdminRead,
        Self::MetricsScrape,
        Self::ReleasesPublish,
        Self::AdminOps,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AdminRead => "admin.read",
            Self::MetricsScrape => "metrics.scrape",
            Self::ReleasesPublish => "releases.publish",
            Self::AdminOps => "admin.ops",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scope| scope.as_str() == s)
    }
}

/// How a management session was authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAuth {
    Cookie,
    OperatorToken {
        token_id: Uuid,
        token_prefix: String,
        scopes: Vec<OperatorScope>,
        expires_at: time::OffsetDateTime,
    },
}

/// Parse a raw `kko_<8chars>.<secret>` operator token into `(raw_token, token_prefix)`.
pub fn parse_operator_token(token: &str) -> Option<(&str, &str)> {
    let (prefix, secret) = token.split_once('.')?;
    let suffix = prefix.strip_prefix("kko_")?;
    let prefix_ok = suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let secret_ok = (16..=128).contains(&secret.len()) && secret.bytes().all(|b| b.is_ascii_graphic());
    (prefix_ok && secret_ok).then_some((token, prefix))
}

#[cfg(test)]
mod tests {
    use super::{OperatorScope, parse_operator_token};

    #[test]
    fn operator_scope_round_trips_strings() {
        for scope in OperatorScope::ALL {
            assert_eq!(OperatorScope::parse(scope.as_str()), Some(scope));
        }
        assert_eq!(OperatorScope::parse("unknown"), None);
    }

    #[test]
    fn parse_operator_token_accepts_kko_and_rejects_kkp_or_malformed() {
        let valid = "kko_Ab12_-xy.secret_token_1234567890";
        assert_eq!(parse_operator_token(valid), Some((valid, "kko_Ab12_-xy")));
        assert_eq!(parse_operator_token("kkp_Ab12_-xy.secret_token_1234567890"), None);
        assert_eq!(parse_operator_token("kko_short.secret_token_1234567890"), None);
        assert_eq!(parse_operator_token("kko_Ab12_-xy.short"), None);
        assert_eq!(parse_operator_token("kko_Ab12_-xy.has space_1234567890"), None);
    }
}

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

/// Strip an HTTP `Bearer <token>` header value (ASCII case-insensitive), returning the trimmed token.
pub fn strip_bearer(header: &str) -> Option<&str> {
    let trimmed = header.trim();
    let head = trimmed.as_bytes().get(..7)?;
    head.eq_ignore_ascii_case(b"bearer ").then(|| trimmed[7..].trim())
}

/// Parse `<prefix_tag><8chars>.<16..=128 graphic ASCII secret>` into `(raw_token, key_prefix)`.
pub fn parse_prefixed_token<'a>(token: &'a str, prefix_tag: &str) -> Option<(&'a str, &'a str)> {
    let (prefix, secret) = token.split_once('.')?;
    let suffix = prefix.strip_prefix(prefix_tag)?;
    let prefix_ok = suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let secret_ok = (16..=128).contains(&secret.len()) && secret.bytes().all(|b| b.is_ascii_graphic());
    (prefix_ok && secret_ok).then_some((token, prefix))
}

/// Parse a raw `kko_<8chars>.<secret>` operator token into `(raw_token, token_prefix)`.
pub fn parse_operator_token(token: &str) -> Option<(&str, &str)> {
    parse_prefixed_token(token, "kko_")
}

#[cfg(test)]
mod tests {
    use super::{OperatorScope, parse_operator_token, parse_prefixed_token, strip_bearer};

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

    #[test]
    fn strip_bearer_and_prefixed_token_handle_edge_inputs() {
        assert_eq!(strip_bearer("  bearer   tok123  "), Some("tok123"));
        assert_eq!(strip_bearer("Bearer "), None);
        assert_eq!(strip_bearer("\u{00e9}\u{00e9}\u{00e9}x"), None);
        assert_eq!(
            parse_prefixed_token("kkp_Ab12_-xy.secret_token_1234567890", "kkp_"),
            Some(("kkp_Ab12_-xy.secret_token_1234567890", "kkp_Ab12_-xy"))
        );
        assert_eq!(
            parse_prefixed_token("kkp_Ab12_-xy.has\tcontrol_1234567890", "kkp_"),
            None
        );
    }
}

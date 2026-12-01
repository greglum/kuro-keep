//! Upstream MCP server registrations: the stored row, its validation and its operator view.
//! A registration is inert. Nothing here resolves a name or opens a connection, `/mcp` never
//! reads the table, and `enabled` stays false (refused here and by the table's check). Only the
//! explicit operator action in `mcp_discovery` contacts an upstream.

use std::path::Path;

use kernel::ApiError;
use serde_json::{Value, json};

use crate::{
    connection::{Auth, AuthKind, secrets},
    egress,
};

/// A stored upstream row. The timestamps are selected as JSON (`COLUMNS`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Row {
    pub id: String,
    pub display_name: String,
    pub endpoint_url: String,
    pub auth: sqlx::types::Json<Auth>,
    pub allow_private_network: bool,
    pub enabled: bool,
    pub created_by: uuid::Uuid,
    pub created_at: Value,
    pub updated_at: Value,
}

pub const COLUMNS: &str = "id, display_name, endpoint_url, auth, allow_private_network, enabled, created_by, \
     to_jsonb(created_at) AS created_at, to_jsonb(updated_at) AS updated_at";

impl Row {
    pub fn settings(&self) -> Settings {
        Settings {
            endpoint_url: self.endpoint_url.clone(),
            auth: self.auth.0.clone(),
            allow_private_network: self.allow_private_network,
        }
    }

    /// The operator view: the secret appears only as `{ref, set}`, where `set` means it
    /// resolves under the connection scope (`connection::secrets`).
    pub async fn redacted(&self, secrets_dir: &Path) -> Value {
        let auth = &self.auth.0;
        let secret = match &auth.secret {
            Some(r) => {
                let set = secrets::resolve(r, secrets_dir).await.is_ok();
                Some(json!({ "ref": String::from(r.clone()), "set": set }))
            }
            None => None,
        };
        json!({
            "id": self.id,
            "display_name": self.display_name,
            "endpoint_url": self.endpoint_url,
            "auth": { "kind": auth.kind, "secret": secret },
            "allow_private_network": self.allow_private_network,
            "enabled": self.enabled,
            "created_by": self.created_by,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

/// The settings validated together on create, and on every patch that changes one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub endpoint_url: String,
    pub auth: Auth,
    pub allow_private_network: bool,
}

impl Settings {
    /// Lexical URL and IP literal checks plus the secret scope. No DNS and no outbound call.
    pub async fn validate(&self, secrets_dir: &Path) -> Result<(), ApiError> {
        self.check_auth()?;
        self.check_endpoint()?;
        if let Some(r) = &self.auth.secret {
            secrets::check(r, secrets_dir)
                .await
                .map_err(|e| ApiError::validation(e).field("/auth/secret"))?;
        }
        Ok(())
    }

    fn check_auth(&self) -> Result<(), ApiError> {
        let a = &self.auth;
        match a.kind {
            AuthKind::None | AuthKind::Bearer => {}
            AuthKind::ApiKeyHeader | AuthKind::Basic | AuthKind::ApiKey => {
                return Err(
                    ApiError::validation("an MCP upstream takes auth kind none or bearer")
                        .field("/auth/kind"),
                );
            }
        }
        if a.header.is_some() {
            return Err(ApiError::validation("an MCP upstream takes no auth header").field("/auth/header"));
        }
        match (a.kind, &a.secret) {
            (AuthKind::None, Some(_)) => {
                Err(ApiError::validation("auth kind none takes no secret").field("/auth/secret"))
            }
            (AuthKind::Bearer, None) => Err(ApiError::validation(
                "bearer auth needs a secret reference (env:NAME or file:/path)",
            )
            .field("/auth/secret")),
            _ => Ok(()),
        }
    }

    fn check_endpoint(&self) -> Result<(), ApiError> {
        let url = &self.endpoint_url;
        // The URL parser strips control characters and surrounding spaces, so a URL holding
        // them would pass as another string than the one stored.
        if url.len() > MAX_ENDPOINT_BYTES || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(ApiError::validation(ENDPOINT_RULE).field("/endpoint_url"));
        }
        let credential = self.auth.kind != AuthKind::None;
        egress::check_url(url, self.allow_private_network, credential)
            .map(|_| ())
            // The egress text names a connection's `base_url`; this body calls it `endpoint_url`.
            .map_err(|e| ApiError::validation(e.0.replace("base_url", "endpoint_url")).field("/endpoint_url"))
    }
}

const MAX_ENDPOINT_BYTES: usize = 2048;
const ENDPOINT_RULE: &str =
    "endpoint_url must be at most 2048 bytes, with no whitespace or control characters";

/// Refuse a body that asks for an enabled upstream: nothing governs upstream execution yet.
pub fn check_disabled(enabled: Option<bool>) -> Result<(), ApiError> {
    if enabled == Some(true) {
        return Err(ApiError::validation(
            "Upstream MCP execution is not enabled yet; an upstream must be registered disabled.",
        )
        .field("/enabled")
        .fix("Set enabled to false or omit it."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    async fn field(auth: Value, url: &str, private: bool) -> Option<String> {
        let s = Settings {
            endpoint_url: url.to_owned(),
            auth: serde_json::from_value(auth).expect("auth"),
            allow_private_network: private,
        };
        let dir = Path::new("/etc/middleware/connections");
        match s.validate(dir).await {
            Ok(()) => None,
            Err(e) => Some(e.field.expect("every refusal names its field")),
        }
    }

    #[tokio::test]
    async fn auth_endpoint_and_secret_scope_are_checked_together() {
        let none = json!({ "kind": "none" });
        let bearer = json!({ "kind": "bearer", "secret": "env:KUROKEEP_CONN_MCP_UPSTREAM" });
        let secret = "env:KUROKEEP_CONN_MCP_UPSTREAM";
        let public = "https://mcp.example.test/mcp";
        for (auth, url, private, want) in [
            (none.clone(), public, false, None),
            (bearer.clone(), public, false, None),
            (none.clone(), "http://10.0.0.5/mcp", true, None),
            (bearer.clone(), "http://127.0.0.1:9/mcp", true, None),
            // Auth: none or bearer, a secret exactly when bearer, never a header.
            (
                json!({ "kind": "none", "secret": secret }),
                public,
                false,
                Some("/auth/secret"),
            ),
            (json!({ "kind": "bearer" }), public, false, Some("/auth/secret")),
            (
                json!({ "kind": "none", "header": "x-key" }),
                public,
                false,
                Some("/auth/header"),
            ),
            (
                json!({ "kind": "bearer", "secret": secret, "header": "x-key" }),
                public,
                false,
                Some("/auth/header"),
            ),
            (
                json!({ "kind": "api_key_header", "secret": secret, "header": "x-key" }),
                public,
                false,
                Some("/auth/kind"),
            ),
            (
                json!({ "kind": "basic", "secret": secret }),
                public,
                false,
                Some("/auth/kind"),
            ),
            (
                json!({ "kind": "api_key", "secret": secret }),
                public,
                false,
                Some("/auth/kind"),
            ),
            // Secret scope.
            (
                json!({ "kind": "bearer", "secret": "env:DATABASE_URL" }),
                public,
                false,
                Some("/auth/secret"),
            ),
            // Endpoint: the egress rules, plus no text the URL parser would strip.
            (none.clone(), "https://10.0.0.5/mcp", false, Some("/endpoint_url")),
            (
                none.clone(),
                "http://mcp.example.test/mcp",
                false,
                Some("/endpoint_url"),
            ),
            (bearer.clone(), "http://10.0.0.5/mcp", true, Some("/endpoint_url")),
            (bearer, "http://mcp.example.test/mcp", true, Some("/endpoint_url")),
            (
                none.clone(),
                "http://169.254.169.254/latest",
                true,
                Some("/endpoint_url"),
            ),
            (
                none.clone(),
                "https://mcp.example.test/a\nb",
                false,
                Some("/endpoint_url"),
            ),
            (
                none,
                " https://mcp.example.test/mcp",
                false,
                Some("/endpoint_url"),
            ),
        ] {
            assert_eq!(
                field(auth.clone(), url, private).await.as_deref(),
                want,
                "{auth} {url}"
            );
        }
    }
}

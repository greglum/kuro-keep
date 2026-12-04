//! Which upstream MCP tools a key may see and call: one statement holds every rule, so `tools/list`
//! and `tools/call` cannot disagree. A tool qualifies only when its upstream and the key's app are
//! enabled, it is approved for exactly the definition it has now and the upstream still lists it,
//! the caller can open the app, and both an app grant and a user or group grant name that tool.
//! Callers check the `mcp.call` scope first. Served text is the pinned copy, never live upstream
//! text. A name is matched whole against `upstream__<upstream_id>__<tool_name>`, never split.

use kernel::api_key::ApiKeyAuth;
use serde_json::{Value, json};
use sqlx::PgConnection;

/// The prefix of every upstream tool name on `/mcp`.
pub(crate) const PREFIX: &str = "upstream__";

/// Tools listed at most: a page of pinned tools from many upstreams.
// shortcut: one unpaged list, as `tools/list` is here; page it if a key sees more than this.
const MAX_LISTED: i64 = 1000;

/// One callable tool as pinned, with what a call checks again before it sends.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub(crate) struct Pinned {
    pub upstream_id: String,
    pub tool_name: String,
    pub description: String,
    pub input_schema: sqlx::types::Json<Value>,
    pub annotations: Option<sqlx::types::Json<Value>>,
    pub definition_sha256: String,
    /// The upstream row's `updated_at`, which changes with its endpoint or credential.
    pub upstream_updated_at: Value,
}

impl Pinned {
    pub fn name(&self) -> String {
        format!("{PREFIX}{}__{}", self.upstream_id, self.tool_name)
    }

    pub fn listed(&self) -> Value {
        let mut tool = json!({
            "name": self.name(),
            "description": self.description,
            "inputSchema": self.input_schema.0,
        });
        if let Some(a) = &self.annotations {
            tool["annotations"] = a.0.clone();
        }
        tool
    }
}

const AUTHORIZED: &str = r#"
    SELECT t.upstream_id, t.tool_name, t.description, t.input_schema, t.annotations,
           t.definition_sha256, to_jsonb(u.updated_at) AS upstream_updated_at
      FROM mcp_upstream_tools t
      JOIN mcp_upstreams u ON u.id = t.upstream_id AND u.enabled
      JOIN apps a ON a.id = $2 AND a.enabled
      JOIN app_mcp_tool_grants ag
        ON ag.app_id = a.id AND ag.upstream_id = t.upstream_id AND ag.tool_name = t.tool_name
     WHERE t.approved AND NOT t.removed_upstream AND t.approved_sha256 = t.definition_sha256
       AND (EXISTS (SELECT 1 FROM user_app_access ua WHERE ua.app_id = a.id AND ua.principal_id = $1)
            OR EXISTS (SELECT 1 FROM group_members gm
                         JOIN group_app_access ga ON ga.group_id = gm.group_id
                        WHERE gm.principal_id = $1 AND ga.app_id = a.id))
       AND (EXISTS (SELECT 1 FROM user_mcp_tool_grants ug
                     WHERE ug.principal_id = $1 AND ug.upstream_id = t.upstream_id AND ug.tool_name = t.tool_name)
            OR EXISTS (SELECT 1 FROM group_members gm
                         JOIN group_mcp_tool_grants gg ON gg.group_id = gm.group_id
                        WHERE gm.principal_id = $1 AND gg.upstream_id = t.upstream_id
                          AND gg.tool_name = t.tool_name))
       AND ($3::text IS NULL OR 'upstream__' || t.upstream_id || '__' || t.tool_name = $3)
     ORDER BY t.upstream_id, t.tool_name
     LIMIT $4
"#;

async fn authorized(
    conn: &mut PgConnection,
    key: &ApiKeyAuth,
    name: Option<&str>,
    limit: i64,
) -> Result<Vec<Pinned>, sqlx::Error> {
    sqlx::query_as(AUTHORIZED)
        .bind(key.principal.id)
        .bind(&key.app_id)
        .bind(name)
        .bind(limit)
        .fetch_all(conn)
        .await
}

/// Every upstream tool this key may call now.
pub(crate) async fn list(conn: &mut PgConnection, key: &ApiKeyAuth) -> Result<Vec<Pinned>, sqlx::Error> {
    authorized(conn, key, None, MAX_LISTED).await
}

/// The one tool `name` names for this key, or `None`. Upstream ids hold no `_`, so two rows can
/// never share a name; a second match is still refused rather than guessed between.
pub(crate) async fn resolve(
    conn: &mut PgConnection,
    key: &ApiKeyAuth,
    name: &str,
) -> Result<Option<Pinned>, sqlx::Error> {
    let mut rows = authorized(conn, key, Some(name), 2).await?;
    Ok(match rows.len() {
        1 => rows.pop(),
        _ => None,
    })
}

//! Which upstream MCP tools a key may see and call: one statement holds every rule, so `tools/list`
//! and `tools/call` cannot disagree. A tool qualifies only when the key is still unrevoked and
//! unexpired, its principal is not disabled, its upstream and the key's app are enabled, it is approved for exactly the
//! definition it has now and the upstream still lists it, the caller can open the app, and both
//! an app grant and a user or group grant name that tool. Callers check the `mcp.call` scope
//! first. Served text is the pinned copy, never live upstream text. A name is matched whole
//! against `upstream__<upstream_id>__<tool_name>`, never split. `tools/list` pages by that name in
//! byte order: the cursor is the last name of the page before. A stored definition over its exact
//! 64 KiB schema or 8 KiB annotations cap, numbers written out in full, is never served: SQL
//! first leaves out any past twice those sizes as `jsonb::text` (128 KiB and 16 KiB), and
//! `Pinned::fits_caps` then drops the rest in `page` and `resolve`, so a listed tool can be called.

use kernel::api_key::ApiKeyAuth;
use serde_json::{Value, json};
use sqlx::{PgConnection, types::Json};

use super::schema_check::{
    MAX_SCHEMA_BYTES, MAX_SQL_ANNOTATIONS_TEXT_BYTES, MAX_SQL_SCHEMA_TEXT_BYTES, check_annotations,
    fits_expanded_bytes,
};
use crate::mcp_upstreams::Settings;

/// The prefix of every upstream tool name on `/mcp`.
pub(crate) const PREFIX: &str = "upstream__";

/// Upstream tools on one `tools/list` page.
pub(crate) const PAGE: usize = 200;
/// The longest cursor taken: more than any name this statement can answer.
const MAX_CURSOR_BYTES: usize = 1024;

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

    /// Whether the definition is within its exact size caps, as a sync would have had to be.
    fn fits_caps(&self) -> bool {
        fits_expanded_bytes(&self.input_schema.0, MAX_SCHEMA_BYTES)
            && self
                .annotations
                .as_ref()
                .is_none_or(|a| check_annotations(&a.0).is_ok())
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

// `AUTHORIZED` writes these read caps as literals, so a change to either must change the SQL too.
const _: () = assert!(MAX_SQL_SCHEMA_TEXT_BYTES == 131_072);
const _: () = assert!(MAX_SQL_ANNOTATIONS_TEXT_BYTES == 16_384);

/// A stored definition too large to read back as text is never served, however it was approved.
const AUTHORIZED: &str = r#"
    SELECT t.upstream_id, t.tool_name, t.description, t.input_schema, t.annotations,
           t.definition_sha256, to_jsonb(u.updated_at) AS upstream_updated_at
      FROM mcp_upstream_tools t
      JOIN mcp_upstreams u ON u.id = t.upstream_id AND u.enabled
      JOIN principals p ON p.id = $1 AND p.disabled_at IS NULL
      JOIN apps a ON a.id = $2 AND a.enabled
      JOIN api_keys k ON k.id = $6 AND k.app_id = a.id AND k.principal_id = $1 AND k.revoked_at IS NULL
                     AND (k.expires_at IS NULL OR k.expires_at > now())
      JOIN app_mcp_tool_grants ag
        ON ag.app_id = a.id AND ag.upstream_id = t.upstream_id AND ag.tool_name = t.tool_name
     WHERE t.approved AND NOT t.removed_upstream AND t.approved_sha256 = t.definition_sha256
       AND octet_length(t.input_schema::text) <= 131072
       AND (t.annotations IS NULL OR octet_length(t.annotations::text) <= 16384)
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
       AND ($5::text IS NULL OR ('upstream__' || t.upstream_id || '__' || t.tool_name) COLLATE "C" > $5)
       AND ($7::text IS NULL OR (u.endpoint_url, u.auth, u.allow_private_network) = ($7, $8, $9))
     ORDER BY ('upstream__' || t.upstream_id || '__' || t.tool_name) COLLATE "C"
     LIMIT $4
"#;

async fn authorized(
    conn: &mut PgConnection,
    key: &ApiKeyAuth,
    name: Option<&str>,
    after: Option<&str>,
    limit: i64,
    settings: Option<&Settings>,
) -> Result<Vec<Pinned>, sqlx::Error> {
    sqlx::query_as(AUTHORIZED)
        .bind(key.principal.id)
        .bind(&key.app_id)
        .bind(name)
        .bind(limit)
        .bind(after)
        .bind(key.id)
        .bind(settings.map(|s| s.endpoint_url.as_str()))
        .bind(settings.map(|s| Json(&s.auth)))
        .bind(settings.map(|s| s.allow_private_network))
        .fetch_all(conn)
        .await
}

/// A cursor `page` can take: a bounded tool name it could have answered.
pub(crate) fn valid_cursor(cursor: &str) -> bool {
    cursor.starts_with(PREFIX) && cursor.len() <= MAX_CURSOR_BYTES && !cursor.contains('\0')
}

/// One page of the upstream tools this key may call now, after `after`, and the cursor of the
/// next page if there is one. A tool over its size caps is skipped, and the page is filled from
/// the rows after it, so a page is full whenever more tools follow.
pub(crate) async fn page(
    conn: &mut PgConnection,
    key: &ApiKeyAuth,
    after: Option<&str>,
) -> Result<(Vec<Pinned>, Option<String>), sqlx::Error> {
    let ask = PAGE as i64 + 1;
    let mut cursor = after.map(str::to_owned);
    let mut out: Vec<Pinned> = Vec::new();
    loop {
        let batch = authorized(conn, key, None, cursor.as_deref(), ask, None).await?;
        let (raw, last_raw) = (batch.len(), batch.last().map(Pinned::name));
        out.extend(batch.into_iter().filter(Pinned::fits_caps));
        if out.len() > PAGE {
            out.truncate(PAGE);
            let next = out.last().map(Pinned::name);
            return Ok((out, next));
        }
        match last_raw {
            Some(last) if raw > PAGE => cursor = Some(last),
            _ => return Ok((out, None)),
        }
    }
}

/// The one tool `name` names for this key, or `None`. Upstream ids hold no `_`, so two rows can
/// never share a name. An optional registration match is part of the same authorization snapshot.
pub(crate) async fn resolve(
    conn: &mut PgConnection,
    key: &ApiKeyAuth,
    name: &str,
    settings: Option<&Settings>,
) -> Result<Option<Pinned>, sqlx::Error> {
    let mut rows = authorized(conn, key, Some(name), None, 2, settings).await?;
    Ok(match rows.len() {
        1 => rows.pop().filter(Pinned::fits_caps),
        _ => None,
    })
}

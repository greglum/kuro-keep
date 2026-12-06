//! Pinning a complete discovery in `mcp_upstream_tools`, in one transaction and only while the
//! registration it was read from still stands. Each tool keeps the SHA-256 of its canonical
//! definition. A tool whose definition changed, or that the upstream no longer lists, loses its
//! approval at once: an approval holds for one hash only (rug-pull defense).

use kernel::{ApiError, ApiResult, Code, sha256_hex};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::answer::Tool;
use crate::{
    mcp::schema_check::{MAX_ANNOTATIONS_BYTES, MAX_SCHEMA_BYTES, fits_expanded_bytes},
    mcp_upstreams::Row,
};

/// The SHA-256 hex of a definition's canonical JSON. `serde_json` maps keep their keys sorted
/// (no `preserve_order`), so equal definitions give equal text whatever order the upstream sent.
pub(crate) fn definition_sha256(
    name: &str,
    title: Option<&str>,
    description: &str,
    input_schema: &Value,
    annotations: Option<&Value>,
) -> String {
    let canonical = json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": input_schema,
        "annotations": annotations,
    });
    sha256_hex(canonical.to_string())
}

/// Store `tools` as the upstream's whole list, and `revision` as the hint of what it speaks, and
/// answer the counts. `409` if the registration changed since it was read. The hint write leaves
/// `updated_at` alone, so it never moves the fence an operator's patch sets.
pub(super) async fn save(db: &PgPool, row: &Row, revision: &str, tools: &[Tool]) -> ApiResult<Value> {
    // PostgreSQL writes a number such as `1e70000` out in full, so size is checked as stored.
    let fits = tools.iter().all(|t| {
        fits_expanded_bytes(&t.input_schema, MAX_SCHEMA_BYTES)
            && t.annotations
                .as_ref()
                .is_none_or(|a| fits_expanded_bytes(a, MAX_ANNOTATIONS_BYTES))
    });
    if !fits {
        return Err(ApiError::with_message(
            Code::UpstreamFailed,
            "Upstream tool definition expands past the storage size limit.",
        ));
    }
    let mut tx = db.begin().await?;
    let unchanged: Option<bool> =
        sqlx::query_scalar("SELECT to_jsonb(updated_at) = $2 FROM mcp_upstreams WHERE id = $1 FOR UPDATE")
            .bind(&row.id)
            .bind(&row.updated_at)
            .fetch_optional(&mut *tx)
            .await?;
    if unchanged != Some(true) {
        return Err(ApiError::new(Code::Conflict));
    }
    sqlx::query("UPDATE mcp_upstreams SET negotiated_protocol_version = $2 WHERE id = $1")
        .bind(&row.id)
        .bind(revision)
        .execute(&mut *tx)
        .await?;
    let (mut added, mut changed, mut unapproved) = (0, 0, 0);
    let mut names = Vec::with_capacity(tools.len());
    for t in tools {
        let description = t.description.as_deref().unwrap_or_default();
        let hash = definition_sha256(
            &t.name,
            t.title.as_deref(),
            description,
            &t.input_schema,
            t.annotations.as_ref(),
        );
        // The old row's values are read from the conflicting row before the update applies.
        let (inserted, was_changed, lost): (bool, bool, bool) = sqlx::query_as(
            "INSERT INTO mcp_upstream_tools AS t
                    (upstream_id, tool_name, title, description, input_schema, annotations, definition_sha256)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (upstream_id, tool_name) DO UPDATE SET
                    title = EXCLUDED.title, description = EXCLUDED.description,
                    input_schema = EXCLUDED.input_schema, annotations = EXCLUDED.annotations,
                    definition_sha256 = EXCLUDED.definition_sha256,
                    approved = t.approved AND NOT t.removed_upstream
                               AND t.approved_sha256 = EXCLUDED.definition_sha256,
                    removed_upstream = false, last_discovered_at = now()
             RETURNING xmax = 0,
                       definition_sha256 IS DISTINCT FROM (SELECT o.definition_sha256 FROM mcp_upstream_tools o
                                                           WHERE o.upstream_id = $1 AND o.tool_name = $2),
                       NOT approved AND COALESCE((SELECT o.approved FROM mcp_upstream_tools o
                                                  WHERE o.upstream_id = $1 AND o.tool_name = $2), false)",
        )
        .bind(&row.id)
        .bind(&t.name)
        .bind(&t.title)
        .bind(description)
        .bind(sqlx::types::Json(&t.input_schema))
        .bind(t.annotations.as_ref().map(sqlx::types::Json))
        .bind(&hash)
        .fetch_one(&mut *tx)
        .await?;
        added += i64::from(inserted);
        changed += i64::from(!inserted && was_changed);
        unapproved += i64::from(!inserted && lost);
        names.push(t.name.clone());
    }
    let (removed, removed_approved): (i64, i64) = sqlx::query_as(
        "WITH gone AS (
             UPDATE mcp_upstream_tools t SET removed_upstream = true, approved = false
               FROM mcp_upstream_tools o
              WHERE t.upstream_id = $1 AND o.upstream_id = t.upstream_id AND o.tool_name = t.tool_name
                AND NOT t.removed_upstream AND NOT (t.tool_name = ANY($2))
          RETURNING o.approved)
         SELECT count(*), count(*) FILTER (WHERE approved) FROM gone",
    )
    .bind(&row.id)
    .bind(&names)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(json!({
        "added": added,
        "changed": changed,
        "removed": removed,
        "unapproved": unapproved + removed_approved,
    }))
}

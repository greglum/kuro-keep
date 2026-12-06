//! What the pinned-tool routes read and send of a stored definition. A stored schema or
//! annotations value that is too large as `jsonb::text` is never read, sent, or approved: SQL
//! leaves it out (`null`) and the row says so, because PostgreSQL writes a number such as
//! `1e70000` out in full.

use serde_json::{Value, json};

use crate::mcp::schema_check::{
    ANNOTATIONS_TOO_LARGE, MAX_SQL_ANNOTATIONS_TEXT_BYTES, MAX_SQL_SCHEMA_TEXT_BYTES, SCHEMA_TOO_LARGE,
    check_annotations, validate_schema,
};

/// One tool as the operator sees it. `drifted` means the definition no longer has the hash that
/// was last approved. `schema_ok` and `ann_ok` are SQL booleans that say whether the stored schema
/// and annotations are small enough to send; a field that is not is `null`.
pub(super) fn item_sql(schema_ok: &str, ann_ok: &str) -> String {
    format!(
        "jsonb_build_object(
    'upstream_id', t.upstream_id, 'tool_name', t.tool_name, 'title', t.title,
    'description', t.description,
    'input_schema', CASE WHEN {schema_ok} THEN t.input_schema END,
    'annotations', CASE WHEN {ann_ok} THEN t.annotations END,
    'input_schema_json', CASE WHEN {schema_ok} THEN jsonb_pretty(t.input_schema) END,
    'annotations_json', CASE WHEN {ann_ok} THEN jsonb_pretty(t.annotations) END,
    'definition_sha256', t.definition_sha256, 'upstream_updated_at', u.updated_at, 'approved', t.approved,
    'approved_sha256', t.approved_sha256, 'approved_by', t.approved_by, 'approved_at', t.approved_at,
    'drifted', t.approved_sha256 IS NOT NULL AND t.approved_sha256 <> t.definition_sha256,
    'removed_upstream', t.removed_upstream, 'last_discovered_at', t.last_discovered_at)"
    )
}

/// SQL that is true when the stored schema is small enough to read as text.
fn schema_ok_sql(column: &str) -> String {
    format!("octet_length({column}::text) <= {MAX_SQL_SCHEMA_TEXT_BYTES}")
}

/// SQL that is true when the stored annotations are absent or small enough to read as text.
fn ann_ok_sql(column: &str) -> String {
    format!("({column} IS NULL OR octet_length({column}::text) <= {MAX_SQL_ANNOTATIONS_TEXT_BYTES})")
}

/// A one-row `sz` source of `schema_ok` and `ann_ok` for the tool alias `t`. `OFFSET 0` keeps
/// PostgreSQL from folding it into each use, so each size is measured once per row.
pub(super) fn sizes_sql() -> String {
    format!(
        "(SELECT {} AS schema_ok, {} AS ann_ok OFFSET 0) sz",
        schema_ok_sql("t.input_schema"),
        ann_ok_sql("t.annotations")
    )
}

/// What approval reads of a stored tool. The schema and annotations are read only when small
/// enough, so one that is not is `None` and `has_annotations` still says it exists.
#[derive(sqlx::FromRow)]
pub(super) struct Stored {
    pub tool_name: String,
    pub definition_sha256: String,
    pub removed_upstream: bool,
    input_schema: Option<sqlx::types::Json<Value>>,
    has_annotations: bool,
    annotations: Option<sqlx::types::Json<Value>>,
}

impl Stored {
    /// The columns of `Stored`, for a query over `mcp_upstream_tools` without an alias.
    pub(super) fn columns() -> String {
        format!(
            "tool_name, definition_sha256, removed_upstream,
             CASE WHEN {} THEN input_schema END AS input_schema,
             annotations IS NOT NULL AS has_annotations,
             CASE WHEN {} THEN annotations END AS annotations",
            schema_ok_sql("input_schema"),
            ann_ok_sql("annotations")
        )
    }

    /// `Err` says why approval cannot accept this definition.
    pub(super) fn check(&self) -> Result<(), String> {
        check_stored_schema(self.input_schema.as_ref().map(|s| &s.0))?;
        check_stored_annotations(self.has_annotations, self.annotations.as_ref().map(|a| &a.0))
    }
}

/// Add `schema_supported`, `schema_error` and `annotations_omitted`, so the operator sees what
/// approval would refuse. An oversized value was left out of the row and cannot be checked.
pub(super) fn with_schema_status(mut item: Value, schema_oversized: bool, ann_oversized: bool) -> Value {
    let schema_error = match schema_oversized {
        true => Some(SCHEMA_TOO_LARGE.to_owned()),
        false => validate_schema(&item["input_schema"]).err(),
    };
    let error = schema_error.or_else(|| match (ann_oversized, item["annotations"].is_null()) {
        (true, _) => Some(ANNOTATIONS_TOO_LARGE.to_owned()),
        (false, true) => None,
        (false, false) => check_annotations(&item["annotations"]).err(),
    });
    item["annotations_omitted"] = json!(ann_oversized);
    item["schema_supported"] = json!(error.is_none());
    item["schema_error"] = json!(error);
    item
}

/// Check a stored schema that the query left out (`None`) when it was too large to read.
fn check_stored_schema(schema: Option<&Value>) -> Result<(), String> {
    match schema {
        None => Err(SCHEMA_TOO_LARGE.to_owned()),
        Some(s) => validate_schema(s),
    }
}

/// Check stored annotations that the query left out (`None` though `has_annotations`) when they
/// were too large to read.
fn check_stored_annotations(has_annotations: bool, annotations: Option<&Value>) -> Result<(), String> {
    match (has_annotations, annotations) {
        (false, _) => Ok(()),
        (true, None) => Err(ANNOTATIONS_TOO_LARGE.to_owned()),
        (true, Some(a)) => check_annotations(a),
    }
}

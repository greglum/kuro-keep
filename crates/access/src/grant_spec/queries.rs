use kernel::{ApiError, ApiResult, page_limit};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListQuery {
    #[serde(rename = "type")]
    pub kind: String,
    pub principal_id: Option<Uuid>,
    pub group_id: Option<String>,
    pub app_id: Option<String>,
    pub resource_id: Option<String>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

const GRANT_TABLES: &[(&str, &str, &str, [bool; 4])] = &[
    (
        "user_app",
        "user_app_access",
        "principal_id, app_id",
        [true, false, true, false],
    ),
    (
        "group_app",
        "group_app_access",
        "group_id, app_id",
        [false, true, true, false],
    ),
    (
        "publisher",
        "app_publishers",
        "app_id, principal_id",
        [true, false, true, false],
    ),
    (
        "app_resource",
        "app_resource_grants",
        "app_id, resource_id, operation",
        [false, false, true, true],
    ),
    (
        "user_resource",
        "user_resource_grants",
        "principal_id, resource_id, operation",
        [true, false, false, true],
    ),
    (
        "group_resource",
        "group_resource_grants",
        "group_id, resource_id, operation",
        [false, true, false, true],
    ),
];

/// Validated list query with table-specific SQL and overflow-checked pagination bounds.
#[derive(Debug)]
pub(crate) struct ListSpec {
    pub sql: String,
    pub principal_id: Option<Uuid>,
    pub group_id: Option<String>,
    pub app_id: Option<String>,
    pub resource_id: Option<String>,
    pub offset: i64,
    pub limit: i64,
    next_offset: i64,
}

impl ListSpec {
    pub(crate) fn parse(q: ListQuery) -> ApiResult<Self> {
        // The order is grant time, then the primary key, as each table's `<table>_granted` index has it.
        let &(_, table, key, allowed_filters) = GRANT_TABLES
            .iter()
            .find(|(k, ..)| *k == q.kind)
            .ok_or_else(|| {
                ApiError::validation(
                    "type must be user_app, group_app, app_resource, user_resource, group_resource or publisher",
                )
            })?;
        let sent = [
            q.principal_id.is_some(),
            q.group_id.is_some(),
            q.app_id.is_some(),
            q.resource_id.is_some(),
        ];
        if sent
            .iter()
            .zip(allowed_filters)
            .any(|(s, allowed)| *s && !allowed)
        {
            return Err(ApiError::validation("a filter does not apply to this grant type"));
        }
        let offset: i64 = match q.cursor.as_deref() {
            None => 0,
            Some(c) => c
                .parse()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| ApiError::validation("cursor is invalid"))?,
        };
        let limit = page_limit(q.limit);
        let next_offset = offset
            .checked_add(limit)
            .ok_or_else(|| ApiError::validation("cursor is invalid"))?;
        // Each sent filter is its own statement text, so a cached generic plan can use its index;
        // an unsent one only types its parameter. Table and column names come from the fixed
        // table above, never from input.
        let filter = |sent: bool, col: &str, n: u8, ty: &str| {
            if sent {
                format!(" AND {col} = ${n}")
            } else {
                format!(" AND ${n}::{ty} IS NULL")
            }
        };
        // Only the page's rows become JSON; the rows OFFSET skips are read from the index and dropped.
        let sql = format!(
            "SELECT to_jsonb(t) FROM (SELECT * FROM {table} WHERE true{}{}{}{}
                                       ORDER BY granted_at, {key} OFFSET $5 LIMIT $6) t
              ORDER BY granted_at, {key}",
            filter(sent[0], "principal_id", 1, "uuid"),
            filter(sent[1], "group_id", 2, "text"),
            filter(sent[2], "app_id", 3, "text"),
            filter(sent[3], "resource_id", 4, "text"),
        );
        Ok(Self {
            sql,
            principal_id: q.principal_id,
            group_id: q.group_id,
            app_id: q.app_id,
            resource_id: q.resource_id,
            offset,
            limit,
            next_offset,
        })
    }

    pub(crate) fn next_cursor(&self, item_count: usize) -> Option<String> {
        (i64::try_from(item_count).ok() == Some(self.limit)).then(|| self.next_offset.to_string())
    }
}

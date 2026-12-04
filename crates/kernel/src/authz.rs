//! The one authorization rule for resource operations: current user-app access, an
//! app-resource-operation grant and a user-resource-operation grant, on enabled records.

use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{ApiError, Code};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    #[serde(rename = "sql.query")]
    SqlQuery,
    #[serde(rename = "vector.search")]
    VectorSearch,
    /// The search contract on any store (`search/`); served by vector resources.
    #[serde(rename = "search.query")]
    SearchQuery,
    #[serde(rename = "model.generate")]
    ModelGenerate,
    #[serde(rename = "model.embed")]
    ModelEmbed,
    #[serde(rename = "model.decide")]
    ModelDecide,
    /// Calling an approved upstream MCP tool (`mcp_upstream_tools`). An API key scope only: it is
    /// never a resource operation, so `authorize` and resource grants refuse it.
    #[serde(rename = "mcp.call")]
    McpCall,
}

impl Operation {
    pub const ALL: [Operation; 7] = [
        Self::SqlQuery,
        Self::VectorSearch,
        Self::SearchQuery,
        Self::ModelGenerate,
        Self::ModelEmbed,
        Self::ModelDecide,
        Self::McpCall,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SqlQuery => "sql.query",
            Self::VectorSearch => "vector.search",
            Self::SearchQuery => "search.query",
            Self::ModelGenerate => "model.generate",
            Self::ModelEmbed => "model.embed",
            Self::ModelDecide => "model.decide",
            Self::McpCall => "mcp.call",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.as_str() == s)
    }

    /// Resource kind that can carry this operation. `mcp.call` names a kind no resource has
    /// (`resources.kind` is checked to `sql`, `vector` or `model`), so it never authorizes one.
    pub fn kind(self) -> &'static str {
        match self {
            Self::McpCall => "mcp_upstream",
            Self::SqlQuery => "sql",
            Self::VectorSearch | Self::SearchQuery => "vector",
            Self::ModelGenerate | Self::ModelEmbed | Self::ModelDecide => "model",
        }
    }
}

/// What the authorization decision saw. Recorded on the request so later changes are traceable.
#[derive(Debug, Clone, Serialize)]
pub struct GrantSnapshot {
    pub app_id: String,
    pub principal_id: Uuid,
    pub resource_id: String,
    pub operation: Operation,
    pub resource_revision: i32,
    /// The app's active release when the decision was made, read in the same statement.
    pub active_release: Option<String>,
}

/// Check all three grants in one statement. Callers pass a transaction when they need the
/// decision to be consistent with what they write next.
pub async fn authorize(
    conn: &mut PgConnection,
    principal_id: Uuid,
    app_id: &str,
    resource_id: &str,
    operation: Operation,
) -> Result<GrantSnapshot, ApiError> {
    let row: Option<(i32, Option<String>)> = sqlx::query_as(
        r#"
        SELECT r.current_revision, a.active_release
          FROM resources r
          JOIN apps a ON a.id = $2 AND a.enabled
          JOIN app_resource_grants ag ON ag.app_id = a.id AND ag.resource_id = r.id AND ag.operation = $4
         WHERE r.id = $3 AND r.enabled AND r.kind = $5
           AND (EXISTS (SELECT 1 FROM user_app_access ua WHERE ua.app_id = a.id AND ua.principal_id = $1)
                OR EXISTS (SELECT 1 FROM group_members gm
                             JOIN group_app_access ga ON ga.group_id = gm.group_id
                            WHERE gm.principal_id = $1 AND ga.app_id = a.id))
           AND (EXISTS (SELECT 1 FROM user_resource_grants ug
                         WHERE ug.principal_id = $1 AND ug.resource_id = r.id AND ug.operation = $4)
                OR EXISTS (SELECT 1 FROM group_members gm
                             JOIN group_resource_grants gg ON gg.group_id = gm.group_id
                            WHERE gm.principal_id = $1 AND gg.resource_id = r.id AND gg.operation = $4))
        "#,
    )
    .bind(principal_id)
    .bind(app_id)
    .bind(resource_id)
    .bind(operation.as_str())
    .bind(operation.kind())
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some((resource_revision, active_release)) => Ok(GrantSnapshot {
            app_id: app_id.into(),
            principal_id,
            resource_id: resource_id.into(),
            operation,
            resource_revision,
            active_release,
        }),
        None => Err(missing_grant(conn, principal_id, app_id, resource_id, operation).await?),
    }
}

/// Why `authorize` refused, read only on refusal. A caller without access to the app, or asking
/// about a resource this app has no grant of any kind on, learns nothing more than `forbidden`
/// (so resource ids cannot be probed). Otherwise the fix names the missing grant and operation.
async fn missing_grant(
    conn: &mut PgConnection,
    principal_id: Uuid,
    app_id: &str,
    resource_id: &str,
    operation: Operation,
) -> Result<ApiError, ApiError> {
    let row: Option<(bool, bool, bool)> = sqlx::query_as(
        r#"
        SELECT EXISTS (SELECT 1 FROM app_resource_grants WHERE app_id = $2 AND resource_id = $3 AND operation = $4),
               (EXISTS (SELECT 1 FROM user_resource_grants WHERE principal_id = $1 AND resource_id = $3 AND operation = $4)
                OR EXISTS (SELECT 1 FROM group_members gm
                             JOIN group_resource_grants gg ON gg.group_id = gm.group_id
                            WHERE gm.principal_id = $1 AND gg.resource_id = $3 AND gg.operation = $4)),
               EXISTS (SELECT 1 FROM resources WHERE id = $3 AND enabled AND kind = $5)
          FROM apps a
         WHERE a.id = $2 AND a.enabled
           AND (EXISTS (SELECT 1 FROM user_app_access ua WHERE ua.app_id = a.id AND ua.principal_id = $1)
                OR EXISTS (SELECT 1 FROM group_members gm
                             JOIN group_app_access ga ON ga.group_id = gm.group_id
                            WHERE gm.principal_id = $1 AND ga.app_id = a.id))
           AND EXISTS (SELECT 1 FROM app_resource_grants WHERE app_id = $2 AND resource_id = $3)
        "#,
    )
    .bind(principal_id)
    .bind(app_id)
    .bind(resource_id)
    .bind(operation.as_str())
    .bind(operation.kind())
    .fetch_optional(&mut *conn)
    .await?;
    let op = operation.as_str();
    let fix = match row {
        Some((false, _, _)) => {
            format!("Ask an operator for an app grant (app_resource) of {op} on this resource.")
        }
        Some((true, false, _)) => {
            format!("Ask an operator for a user grant (user_resource) of {op} on this resource for you.")
        }
        Some((true, true, false)) => {
            "The resource is disabled or does not serve this operation; ask an operator.".to_owned()
        }
        _ => return Ok(ApiError::new(Code::Forbidden)),
    };
    Ok(ApiError::new(Code::Forbidden).fix(fix))
}

/// User-app access alone, for launching protected app content.
pub async fn has_app_access(
    conn: &mut PgConnection,
    principal_id: Uuid,
    app_id: &str,
) -> Result<bool, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM apps a
              WHERE a.id = $2 AND a.enabled
                AND (EXISTS (SELECT 1 FROM user_app_access ua WHERE ua.principal_id = $1 AND ua.app_id = a.id)
                     OR EXISTS (SELECT 1 FROM group_members gm
                                  JOIN group_app_access ga ON ga.group_id = gm.group_id
                                 WHERE gm.principal_id = $1 AND ga.app_id = a.id))
         )",
    )
    .bind(principal_id)
    .bind(app_id)
    .fetch_one(&mut *conn)
    .await?)
}

//! Grant request parsing, mutation SQL statements, and list query specs for the six grant types.

use kernel::{authz::Operation, id::is_valid_id};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

mod queries;
pub(crate) use queries::*;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub principal_id: Option<Uuid>,
    pub group_id: Option<String>,
    pub app_id: Option<String>,
    pub resource_id: Option<String>,
    pub operation: Option<String>,
}

/// A grant with exactly the fields its type uses.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Grant {
    UserApp(Uuid, String),
    GroupApp(String, String),
    Publisher(Uuid, String),
    AppResource(String, String, Operation),
    UserResource(Uuid, String, Operation),
    GroupResource(String, String, Operation),
}

impl Grant {
    pub(crate) fn parse(s: &GrantSpec) -> Result<Self, String> {
        let op = || {
            // `mcp.call` is granted per upstream tool (`/api/v1/admin/mcp-upstreams/{id}/grants`).
            s.operation
                .as_deref()
                .and_then(Operation::parse)
                .filter(|o| *o != Operation::McpCall)
                .ok_or_else(|| {
                "operation must be sql.query, vector.search, search.query, model.generate, model.embed or model.decide"
                    .to_owned()
            })
        };
        let id = |v: &Option<String>, name: &str| match v {
            Some(v) if is_valid_id(v) => Ok(v.clone()),
            _ => Err(format!("{name} is required and must be a valid id")),
        };
        let principal = || {
            s.principal_id
                .ok_or_else(|| "principal_id is required".to_owned())
        };
        let unused = |present: bool, name: &str| {
            if present {
                Err(format!("{name} is not used by this grant type"))
            } else {
                Ok(())
            }
        };
        Ok(match s.kind.as_str() {
            "user_app" | "publisher" => {
                unused(
                    s.group_id.is_some() || s.resource_id.is_some() || s.operation.is_some(),
                    "group_id/resource_id/operation",
                )?;
                let (p, a) = (principal()?, id(&s.app_id, "app_id")?);
                if s.kind == "user_app" {
                    Self::UserApp(p, a)
                } else {
                    Self::Publisher(p, a)
                }
            }
            "group_app" => {
                unused(
                    s.principal_id.is_some() || s.resource_id.is_some() || s.operation.is_some(),
                    "principal_id/resource_id/operation",
                )?;
                Self::GroupApp(id(&s.group_id, "group_id")?, id(&s.app_id, "app_id")?)
            }
            "app_resource" => {
                unused(
                    s.principal_id.is_some() || s.group_id.is_some(),
                    "principal_id/group_id",
                )?;
                Self::AppResource(
                    id(&s.app_id, "app_id")?,
                    id(&s.resource_id, "resource_id")?,
                    op()?,
                )
            }
            "user_resource" => {
                unused(s.app_id.is_some() || s.group_id.is_some(), "app_id/group_id")?;
                Self::UserResource(principal()?, id(&s.resource_id, "resource_id")?, op()?)
            }
            "group_resource" => {
                unused(
                    s.principal_id.is_some() || s.app_id.is_some(),
                    "principal_id/app_id",
                )?;
                Self::GroupResource(
                    id(&s.group_id, "group_id")?,
                    id(&s.resource_id, "resource_id")?,
                    op()?,
                )
            }
            _ => {
                return Err(
                    "type must be user_app, group_app, app_resource, user_resource, group_resource or publisher"
                        .into(),
                );
            }
        })
    }

    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::UserApp(..) => "user_app",
            Self::GroupApp(..) => "group_app",
            Self::Publisher(..) => "publisher",
            Self::AppResource(..) => "app_resource",
            Self::UserResource(..) => "user_resource",
            Self::GroupResource(..) => "group_resource",
        }
    }

    pub(crate) fn resource(&self) -> Option<(&str, Operation)> {
        match self {
            Self::AppResource(_, r, o) | Self::UserResource(_, r, o) | Self::GroupResource(_, r, o) => {
                Some((r, *o))
            }
            _ => None,
        }
    }

    pub(crate) fn describe(&self) -> Value {
        match self {
            Self::UserApp(p, a) | Self::Publisher(p, a) => json!({ "principal_id": p, "app_id": a }),
            Self::GroupApp(g, a) => json!({ "group_id": g, "app_id": a }),
            Self::AppResource(a, r, o) => json!({ "app_id": a, "resource_id": r, "operation": o.as_str() }),
            Self::UserResource(p, r, o) => {
                json!({ "principal_id": p, "resource_id": r, "operation": o.as_str() })
            }
            Self::GroupResource(g, r, o) => {
                json!({ "group_id": g, "resource_id": r, "operation": o.as_str() })
            }
        }
    }

    pub(crate) fn query(
        &self,
        insert: bool,
        actor: Uuid,
    ) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
        let sql = match (self, insert) {
            (Self::UserApp(..), true) => {
                "INSERT INTO user_app_access (principal_id, app_id, granted_by) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
            }
            (Self::UserApp(..), false) => {
                "DELETE FROM user_app_access WHERE principal_id = $1 AND app_id = $2"
            }
            (Self::GroupApp(..), true) => {
                "INSERT INTO group_app_access (group_id, app_id, granted_by) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
            }
            (Self::GroupApp(..), false) => "DELETE FROM group_app_access WHERE group_id = $1 AND app_id = $2",
            (Self::Publisher(..), true) => {
                "INSERT INTO app_publishers (principal_id, app_id, granted_by) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
            }
            (Self::Publisher(..), false) => {
                "DELETE FROM app_publishers WHERE principal_id = $1 AND app_id = $2"
            }
            (Self::AppResource(..), true) => {
                "INSERT INTO app_resource_grants (app_id, resource_id, operation, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING"
            }
            (Self::AppResource(..), false) => {
                "DELETE FROM app_resource_grants WHERE app_id = $1 AND resource_id = $2 AND operation = $3"
            }
            (Self::UserResource(..), true) => {
                "INSERT INTO user_resource_grants (principal_id, resource_id, operation, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING"
            }
            (Self::UserResource(..), false) => {
                "DELETE FROM user_resource_grants WHERE principal_id = $1 AND resource_id = $2 AND operation = $3"
            }
            (Self::GroupResource(..), true) => {
                "INSERT INTO group_resource_grants (group_id, resource_id, operation, granted_by) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING"
            }
            (Self::GroupResource(..), false) => {
                "DELETE FROM group_resource_grants WHERE group_id = $1 AND resource_id = $2 AND operation = $3"
            }
        };
        let q = sqlx::query(sql);
        let q = match self {
            Self::UserApp(p, a) | Self::Publisher(p, a) => q.bind(*p).bind(a.as_str()),
            Self::GroupApp(g, a) => q.bind(g.as_str()).bind(a.as_str()),
            Self::AppResource(a, r, o) => q.bind(a.as_str()).bind(r.as_str()).bind(o.as_str()),
            Self::UserResource(p, r, o) => q.bind(*p).bind(r.as_str()).bind(o.as_str()),
            Self::GroupResource(g, r, o) => q.bind(g.as_str()).bind(r.as_str()).bind(o.as_str()),
        };
        if insert { q.bind(actor) } else { q }
    }
}

#[cfg(test)]
mod tests {
    use kernel::Code;

    use super::*;

    fn mk(
        kind: &str,
        principal_id: Option<Uuid>,
        group_id: Option<&str>,
        app_id: Option<&str>,
        resource_id: Option<&str>,
        operation: Option<&str>,
    ) -> GrantSpec {
        GrantSpec {
            kind: kind.into(),
            principal_id,
            group_id: group_id.map(str::to_owned),
            app_id: app_id.map(str::to_owned),
            resource_id: resource_id.map(str::to_owned),
            operation: operation.map(str::to_owned),
        }
    }

    #[test]
    fn grant_parse_accepts_all_six_variants_and_rejects_invalid_shapes() {
        let p = Uuid::nil();
        let valid = [
            (
                mk("user_app", Some(p), None, Some("app-1"), None, None),
                Grant::UserApp(p, "app-1".into()),
            ),
            (
                mk("group_app", None, Some("eng"), Some("app-1"), None, None),
                Grant::GroupApp("eng".into(), "app-1".into()),
            ),
            (
                mk("publisher", Some(p), None, Some("app-1"), None, None),
                Grant::Publisher(p, "app-1".into()),
            ),
            (
                mk(
                    "app_resource",
                    None,
                    None,
                    Some("app-1"),
                    Some("db-1"),
                    Some("sql.query"),
                ),
                Grant::AppResource("app-1".into(), "db-1".into(), Operation::SqlQuery),
            ),
            (
                mk(
                    "user_resource",
                    Some(p),
                    None,
                    None,
                    Some("vec-1"),
                    Some("search.query"),
                ),
                Grant::UserResource(p, "vec-1".into(), Operation::SearchQuery),
            ),
            (
                mk(
                    "group_resource",
                    None,
                    Some("eng"),
                    None,
                    Some("llm-1"),
                    Some("model.generate"),
                ),
                Grant::GroupResource("eng".into(), "llm-1".into(), Operation::ModelGenerate),
            ),
        ];
        for (input, expected) in valid {
            assert_eq!(Grant::parse(&input).expect("valid grant"), expected);
        }

        let invalid = [
            mk("user_app", Some(p), Some("eng"), Some("app-1"), None, None),
            mk("unknown", None, None, None, None, None),
            mk("user_app", Some(p), None, Some("BAD_ID"), None, None),
            mk(
                "app_resource",
                None,
                None,
                Some("app-1"),
                Some("db-1"),
                Some("bogus.op"),
            ),
            // An API key scope, never a resource grant.
            mk(
                "app_resource",
                None,
                None,
                Some("app-1"),
                Some("db-1"),
                Some("mcp.call"),
            ),
        ];
        for bad in invalid {
            assert!(Grant::parse(&bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn list_spec_builds_indexed_sql_and_rejects_disallowed_filters() {
        let parsed = ListSpec::parse(ListQuery {
            kind: "user_resource".into(),
            principal_id: Some(Uuid::nil()),
            resource_id: Some("db-1".into()),
            limit: Some(25),
            ..Default::default()
        })
        .expect("valid list spec");
        assert!(parsed.sql.contains("FROM user_resource_grants"));
        assert!(parsed.sql.contains("AND principal_id = $1"));
        assert!(parsed.sql.contains("AND $2::text IS NULL"));
        assert!(parsed.sql.contains("AND $3::text IS NULL"));
        assert!(parsed.sql.contains("AND resource_id = $4"));
        assert!(
            parsed
                .sql
                .contains("ORDER BY granted_at, principal_id, resource_id, operation")
        );
        assert_eq!((parsed.offset, parsed.limit), (0, 25));

        let bad_filter = ListSpec::parse(ListQuery {
            kind: "user_app".into(),
            group_id: Some("eng".into()),
            ..Default::default()
        })
        .expect_err("group_id does not apply to user_app");
        assert_eq!(bad_filter.code, Code::ValidationFailed);

        let bad_kind = ListSpec::parse(ListQuery {
            kind: "nope".into(),
            ..Default::default()
        })
        .expect_err("unknown grant type");
        assert_eq!(bad_kind.code, Code::ValidationFailed);
    }

    #[test]
    fn list_spec_rejects_offset_limit_overflow_and_invalid_cursors() {
        for bad_cursor in [
            "-1",
            "abc",
            "",
            &i64::MAX.to_string(),
            &(i64::MAX - 10).to_string(),
        ] {
            let err = ListSpec::parse(ListQuery {
                kind: "user_app".into(),
                cursor: Some(bad_cursor.into()),
                limit: Some(50),
                ..Default::default()
            })
            .expect_err("overflow or invalid cursor must fail validation");
            assert_eq!(err.code, Code::ValidationFailed, "cursor={bad_cursor}");
        }

        let boundary = ListSpec::parse(ListQuery {
            kind: "group_app".into(),
            cursor: Some((i64::MAX - 50).to_string()),
            limit: Some(50),
            ..Default::default()
        })
        .expect("boundary cursor");
        assert_eq!(boundary.next_cursor(50), Some(i64::MAX.to_string()));
        assert_eq!(boundary.next_cursor(49), None);

        let min_overflow = ListSpec::parse(ListQuery {
            kind: "publisher".into(),
            cursor: Some(i64::MAX.to_string()),
            limit: Some(0),
            ..Default::default()
        })
        .expect_err("clamped limit=1 still overflows i64::MAX");
        assert_eq!(min_overflow.code, Code::ValidationFailed);
    }
}

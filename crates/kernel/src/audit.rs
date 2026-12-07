//! Audit events: actor, action, target, outcome and correlation. Detail is metadata only;
//! callers must not pass credentials, prompts, rows, documents or model text.

use serde_json::{Value, json};
use sqlx::{PgExecutor, PgPool};
use uuid::Uuid;

/// Canonical audit target kinds accepted by `audit::record` and mirrored by the Console
/// Operations -> Audit filter (`AUDIT_TARGET_KINDS`).
pub const TARGET_KINDS: &[&str] = &[
    "api_key",
    "app",
    "audit",
    "connection",
    "corpus",
    "corpus_document",
    "grant",
    "group",
    "guardrail_lock",
    "guardrail_policy",
    "mcp_upstream",
    "mcp_upstream_tool",
    "model_route",
    "operator_token",
    "origin",
    "paid_operation",
    "principal",
    "principal_budget",
    "prompt",
    "release",
    "requests",
    "resource",
    "session",
];

#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    Success,
    Refused,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Refused => "refused",
        }
    }
}

/// Who performed an audited action.
#[derive(Debug, Clone, Copy)]
pub enum Actor {
    /// A signed-in principal, in one HTTP request.
    Principal { id: Uuid, request: Uuid },
    /// The `kurokeep` CLI inside the container. Recorded with `actor_principal` NULL and
    /// `"source": "cli"` in the detail.
    Cli,
}

impl Actor {
    /// The principal to record as the uploader or actor, if any.
    pub fn principal(self) -> Option<Uuid> {
        match self {
            Self::Principal { id, .. } => Some(id),
            Self::Cli => None,
        }
    }

    /// A successful action by this actor.
    pub fn success<'a>(self, action: &'a str, target: (&'a str, &'a str), detail: Value) -> Event<'a> {
        let (actor, request_id, detail) = match self {
            Self::Principal { id, request } => (Some(id), Some(request), detail),
            Self::Cli => (None, None, with_cli_source(detail)),
        };
        Event {
            actor,
            action,
            target_kind: target.0,
            target_id: target.1,
            outcome: Outcome::Success,
            request_id,
            detail,
        }
    }
}

fn with_cli_source(detail: Value) -> Value {
    match detail {
        Value::Object(mut m) => {
            m.insert("source".into(), json!("cli"));
            Value::Object(m)
        }
        Value::Null => json!({ "source": "cli" }),
        other => json!({ "source": "cli", "detail": other }),
    }
}

pub struct Event<'a> {
    pub actor: Option<Uuid>,
    pub action: &'a str,
    pub target_kind: &'a str,
    pub target_id: &'a str,
    pub outcome: Outcome,
    pub request_id: Option<Uuid>,
    pub detail: Value,
}

impl<'a> Event<'a> {
    /// A successful action by `actor` in request `request_id`.
    pub fn success(
        actor: Uuid,
        request_id: Uuid,
        action: &'a str,
        target: (&'a str, &'a str),
        detail: Value,
    ) -> Self {
        Actor::Principal {
            id: actor,
            request: request_id,
        }
        .success(action, target, detail)
    }
}

pub async fn record<'e>(db: impl PgExecutor<'e>, e: Event<'_>) -> Result<(), sqlx::Error> {
    debug_assert!(
        TARGET_KINDS.contains(&e.target_kind),
        "unregistered audit target_kind: {}",
        e.target_kind
    );
    sqlx::query(
        "INSERT INTO audit_events (actor_principal, action, target_kind, target_id, outcome, request_id, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(e.actor)
    .bind(e.action)
    .bind(e.target_kind)
    .bind(e.target_id)
    .bind(e.outcome.as_str())
    .bind(e.request_id)
    .bind(e.detail)
    .execute(db)
    .await?;
    Ok(())
}

/// Record a refused attempt outside the (rolled back) transaction. A failed audit write is
/// logged; the caller still returns its original refusal.
pub async fn refused(
    db: &PgPool,
    actor: Uuid,
    request_id: Uuid,
    action: &str,
    target: (&str, &str),
    detail: Value,
) {
    let actor = Actor::Principal {
        id: actor,
        request: request_id,
    };
    refused_by(db, actor, action, target, detail).await;
}

/// [`refused`] for any [`Actor`].
pub async fn refused_by(db: &PgPool, actor: Actor, action: &str, target: (&str, &str), detail: Value) {
    let event = Event {
        outcome: Outcome::Refused,
        ..actor.success(action, target, detail)
    };
    if let Err(e) = record(db, event).await {
        tracing::warn!(error = %e, action, "audit write failed");
    }
}

//! Audited admin DELETE: atomic audit write, cascades, success metadata and repeat delete.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::types::Uuid;

use crate::gp_support::Harness;

const PROMPT_ROWS: &str = "SELECT (SELECT COUNT(*) FROM prompts WHERE id = $1),
    (SELECT COUNT(*) FROM prompt_revisions WHERE prompt_id = $1)";
const POLICY_ROWS: &str = "SELECT (SELECT COUNT(*) FROM guardrail_locks WHERE policy_id = $1),
    (SELECT COUNT(*) FROM guardrail_hits WHERE policy_id = $1)";

async fn rows(h: &Harness, sql: &'static str, id: &str) -> (i64, i64) {
    sqlx::query_as(sql).bind(id).fetch_one(&h.db).await.expect("rows")
}

/// Every success event this operator has for `action` on `id`.
async fn successes(h: &Harness, operator: Uuid, action: &str, id: &str) -> Value {
    sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(jsonb_build_array(target_kind, detail, request_id IS NOT NULL)), '[]')
           FROM audit_events
          WHERE actor_principal = $1 AND action = $2 AND target_id = $3 AND outcome = 'success'",
    )
    .bind(operator)
    .bind(action)
    .bind(id)
    .fetch_one(&h.db)
    .await
    .expect("audit events")
}

async fn assert_deleted_once(h: &Harness, operator: Uuid, path: &str, id: &str, action: &str, kind: &str) {
    let expected = json!([[kind, {}, true]]);
    let (status, body) = h.admin(Method::DELETE, path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "delete {id}: {body}");
    assert_eq!(body, json!({ "deleted": true, "id": id }));
    assert_eq!(successes(h, operator, action, id).await, expected);

    let (status, body) = h.admin(Method::DELETE, path, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "repeat delete {id}: {body}");
    assert_eq!(body["error"]["code"], "not_found");
    assert_eq!(successes(h, operator, action, id).await, expected);
}

pub async fn assert_audited_deletes(h: &Harness) {
    let operator: Uuid =
        sqlx::query_scalar("SELECT principal_id FROM sessions WHERE host = $1 AND kind = 'management'")
            .bind(&h.mgmt_host)
            .fetch_one(&h.db)
            .await
            .expect("operator");
    let prompt = "/api/v1/admin/prompts/triage";
    assert_eq!(rows(h, PROMPT_ROWS, "triage").await, (1, 2));

    // A failed audit insert must roll the delete and its cascade back.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_delete_audit() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE EXCEPTION 'audit rejected'; END $$;
         CREATE TRIGGER reject_delete_audit BEFORE INSERT ON audit_events FOR EACH ROW
             WHEN (NEW.action = 'prompt.delete' AND NEW.target_id = 'triage')
             EXECUTE FUNCTION reject_delete_audit()",
    )
    .execute(&h.db)
    .await
    .expect("install audit failure");
    let (status, body) = h.admin(Method::DELETE, prompt, Value::Null).await;
    sqlx::raw_sql("DROP TRIGGER reject_delete_audit ON audit_events; DROP FUNCTION reject_delete_audit()")
        .execute(&h.db)
        .await
        .expect("remove audit failure");
    assert!(status.is_server_error(), "unaudited delete: {status} {body}");
    assert_eq!(rows(h, PROMPT_ROWS, "triage").await, (1, 2));
    assert_eq!(successes(h, operator, "prompt.delete", "triage").await, json!([]));

    assert_deleted_once(h, operator, prompt, "triage", "prompt.delete", "prompt").await;
    assert_eq!(rows(h, PROMPT_ROWS, "triage").await, (0, 0));

    let (locks, hits) = rows(h, POLICY_ROWS, "anti-inject").await;
    assert!(
        locks > 0 && hits > 0,
        "cascade needs children: {locks} locks, {hits} hits"
    );
    assert_deleted_once(
        h,
        operator,
        "/api/v1/admin/guardrails/anti-inject",
        "anti-inject",
        "guardrail.delete",
        "guardrail_policy",
    )
    .await;
    assert_eq!(rows(h, POLICY_ROWS, "anti-inject").await, (0, 0));
}

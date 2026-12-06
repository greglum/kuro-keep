//! Bulk approval of pinned upstream MCP tools (`POST .../approve-tools`) and the schema status in
//! `GET .../tools`. Pinned rows are inserted directly: nothing here contacts an upstream.

// The harness carries SQL and model helpers this suite does not use.
#[allow(dead_code)]
mod mcp_support;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use kernel::sha256_hex;
use mcp_support::Harness;
use serde_json::{Value, json};
use sqlx::types::Uuid;

const BASE: &str = "/api/v1/admin/mcp-upstreams";
const ACTION: &str = "mcp_upstream_tool.bulk_approve";

/// The stored hash of a seeded tool.
fn sha(name: &str) -> String {
    sha256_hex(name)
}

fn reviewed(name: &str) -> Value {
    json!({ "tool_name": name, "expected_sha256": sha(name) })
}

/// Register an upstream and pin `good-a`, `good-b`, `approve-tools`, a removed tool and one with
/// a schema that cannot be checked. Returns its id and registration revision.
async fn seeded(h: &Harness) -> (String, String) {
    let id = format!(
        "bulk-{}",
        h.app_id.strip_prefix("mcpapp-").expect("mcpapp- prefix")
    );
    let body = json!({ "id": id, "display_name": "Bulk", "endpoint_url": "https://mcp.example.test/mcp" });
    let (s, v) = h.admin(Method::POST, BASE, Some(body)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let open = json!({ "type": "object" });
    let referencing = json!({ "type": "object", "properties": { "a": { "$ref": "#/x" } } });
    for (name, schema, removed) in [
        ("good-a", &open, false),
        ("good-b", &open, false),
        ("approve-tools", &open, false),
        ("gone", &open, true),
        ("unchecked", &referencing, false),
    ] {
        sqlx::query(
            "INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, removed_upstream)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&id)
        .bind(name)
        .bind(schema)
        .bind(sha(name))
        .bind(removed)
        .execute(&h.db)
        .await
        .expect("pin tool");
    }
    let listed = tools(h, &id).await;
    let revision = listed[0]["upstream_updated_at"]
        .as_str()
        .expect("upstream_updated_at string")
        .to_owned();
    (id, revision)
}

async fn tools(h: &Harness, id: &str) -> Vec<Value> {
    let (s, v) = h.admin(Method::GET, &format!("{BASE}/{id}/tools"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["items"].as_array().expect("items array").clone()
}

async fn bulk(h: &Harness, id: &str, revision: &str, tools: Vec<Value>) -> (StatusCode, Value) {
    let body = json!({ "expected_upstream_updated_at": revision, "tools": tools });
    h.admin(Method::POST, &format!("{BASE}/{id}/approve-tools"), Some(body))
        .await
}

async fn approved_count(h: &Harness, id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mcp_upstream_tools WHERE upstream_id = $1 AND approved")
        .bind(id)
        .fetch_one(&h.db)
        .await
        .expect("count approved")
}

/// `[outcome, detail]` of the bulk audit events on one upstream, oldest first.
async fn audit(h: &Harness, id: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(outcome, detail) FROM audit_events
          WHERE action = $1 AND target_id = $2 AND request_id IS NOT NULL ORDER BY id",
    )
    .bind(ACTION)
    .bind(id)
    .fetch_all(&h.db)
    .await
    .expect("audit events")
}

async fn cleanup(h: &Harness) {
    let role = &h.reader_role;
    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REASSIGN OWNED BY {role} TO CURRENT_USER; DROP OWNED BY {role}; DROP ROLE IF EXISTS {role}"
    )))
    .execute(&h.db)
    .await;
}

#[tokio::test]
async fn list_marks_unchecked_schemas_and_bulk_approves_the_rest() {
    let h = mcp_support::setup().await;
    let (id, revision) = seeded(&h).await;

    for t in tools(&h, &id).await {
        let supported = t["tool_name"] != "unchecked";
        assert_eq!(t["schema_supported"], json!(supported), "{t}");
        match supported {
            true => assert_eq!(t["schema_error"], Value::Null, "{t}"),
            false => assert!(
                t["schema_error"]
                    .as_str()
                    .expect("schema_error string")
                    .contains("$ref"),
                "{t}"
            ),
        }
    }

    let names = ["good-b", "good-a"];
    let (s, v) = bulk(&h, &id, &revision, names.map(reviewed).to_vec()).await;
    assert_eq!((s, &v), (StatusCode::OK, &json!({ "approved": 2 })));
    for t in tools(&h, &id).await {
        let named = names.iter().any(|n| t["tool_name"] == *n);
        assert_eq!(t["approved"], json!(named), "{t}");
        if named {
            assert_eq!(t["approved_sha256"], t["definition_sha256"], "{t}");
            assert!(
                t["approved_by"].is_string() && t["approved_at"].is_string(),
                "{t}"
            );
        }
    }
    let events = audit(&h, &id).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        (&events[0][0], &events[0][1]["count"]),
        (&json!("success"), &json!(2))
    );
    assert_eq!(
        events[0][1]["tools"][0],
        json!({ "tool_name": "good-b", "definition_sha256": sha("good-b") })
    );

    // The bulk route does not take a tool of the same name away from the single-tool route.
    let body = json!({
        "approved": true, "expected_sha256": sha("approve-tools"),
        "expected_upstream_updated_at": revision
    });
    let (s, v) = h
        .admin(
            Method::PATCH,
            &format!("{BASE}/{id}/tools/approve-tools"),
            Some(body),
        )
        .await;
    assert_eq!((s, &v["approved"]), (StatusCode::OK, &json!(true)), "{v}");
    cleanup(&h).await;
}

#[tokio::test]
async fn one_refused_tool_approves_nothing() {
    let h = mcp_support::setup().await;
    let (id, revision) = seeded(&h).await;
    let good = || reviewed("good-a");
    let mut wrong_hash = reviewed("good-b");
    wrong_hash["expected_sha256"] = json!(sha("another definition"));
    let too_many: Vec<Value> = (0..201).map(|i| reviewed(&format!("t{i}"))).collect();

    let cases = [
        (
            revision.as_str(),
            vec![good(), wrong_hash],
            409,
            "/tools/1/expected_sha256",
        ),
        (
            "2000-01-01T00:00:00+00:00",
            vec![good()],
            409,
            "/expected_upstream_updated_at",
        ),
        (
            &revision,
            vec![good(), reviewed("gone")],
            422,
            "/tools/1/tool_name",
        ),
        (
            &revision,
            vec![good(), reviewed("unchecked")],
            422,
            "/tools/1/tool_name",
        ),
        (
            &revision,
            vec![good(), reviewed("never-pinned")],
            404,
            "/tools/1/tool_name",
        ),
        (&revision, vec![good(), good()], 422, "/tools/1/tool_name"),
        (
            &revision,
            vec![good(), reviewed("nul\0")],
            422,
            "/tools/1/tool_name",
        ),
        (&revision, vec![], 422, "/tools"),
        (&revision, too_many, 422, "/tools"),
    ];
    let count = cases.len();
    for (revision, tools, status, field) in cases {
        let (s, v) = bulk(&h, &id, revision, tools).await;
        assert_eq!(
            (s.as_u16(), v["error"]["field"].as_str()),
            (status, Some(field)),
            "{v}"
        );
        assert_eq!(approved_count(&h, &id).await, 0, "{v}");
    }
    let events = audit(&h, &id).await;
    assert_eq!(events.len(), count, "{events:?}");
    assert!(
        events
            .iter()
            .all(|e| e[0] == "refused" && e[1]["code"].is_string()),
        "{events:?}"
    );

    let (s, v) = bulk(&h, "no-such-upstream", &revision, vec![good()]).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    cleanup(&h).await;
}

#[tokio::test]
async fn a_signed_in_non_operator_cannot_bulk_approve() {
    let h = mcp_support::setup().await;
    let (id, revision) = seeded(&h).await;
    let token = format!("user-{id}");
    sqlx::query(
        "INSERT INTO sessions (id, token_hash, principal_id, kind, host, csrf_token, expires_at)
         VALUES ($1, $2, $3, 'management', $4, 'user-csrf', now() + interval '1 hour')",
    )
    .bind(Uuid::new_v4())
    .bind(sha256_hex(&token))
    .bind(h.user_id)
    .bind(&h.mgmt_host)
    .execute(&h.db)
    .await
    .expect("user session");
    let body = json!({ "expected_upstream_updated_at": revision, "tools": [reviewed("good-a")] });
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{BASE}/{id}/approve-tools"))
        .header(header::HOST, &h.mgmt_host)
        .header(header::ORIGIN, format!("http://{}", h.mgmt_host))
        .header(header::COOKIE, format!("mw_session={token}"))
        .header("x-csrf-token", "user-csrf")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let (s, _, bytes) = h.send(request).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(approved_count(&h, &id).await, 0);
    cleanup(&h).await;
}

#[tokio::test]
async fn oversized_stored_schema_is_uncheckable_and_refused() {
    let h = mcp_support::setup().await;
    let (id, revision) = seeded(&h).await;
    // PostgreSQL jsonb expands large exponents when emitted back as JSON text.
    let expanded: Value =
        serde_json::from_str(r#"{"type":"number","minimum":1e70000}"#).expect("expanded schema");
    sqlx::query(
        "INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256)
         VALUES ($1, 'huge-number', $2, $3)",
    )
    .bind(&id)
    .bind(&expanded)
    .bind(sha("huge-number"))
    .execute(&h.db)
    .await
    .expect("pin huge-number");

    let listed = tools(&h, &id).await;
    let huge = listed
        .iter()
        .find(|t| t["tool_name"] == "huge-number")
        .expect("huge-number listed");
    assert_eq!(huge["schema_supported"], json!(false), "{huge}");
    assert!(
        huge["schema_error"]
            .as_str()
            .expect("schema_error string")
            .contains("64 KiB"),
        "{huge}"
    );

    let (s, v) = bulk(&h, &id, &revision, vec![reviewed("huge-number")]).await;
    assert_eq!(
        (s, v["error"]["field"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("/tools/0/tool_name")),
        "{v}"
    );
    assert_eq!(approved_count(&h, &id).await, 0);
    cleanup(&h).await;
}

/// Pin one tool with an arbitrary stored schema and optional annotations.
async fn pin_schema(h: &Harness, id: &str, name: &str, schema: &Value, annotations: Option<&Value>) {
    sqlx::query(
        "INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, annotations, definition_sha256)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(name)
    .bind(schema)
    .bind(annotations)
    .bind(sha(name))
    .execute(&h.db)
    .await
    .expect("pin tool");
}

#[tokio::test]
async fn schema_too_large_as_sql_text_is_omitted_and_refused() {
    let h = mcp_support::setup().await;
    let (id, revision) = seeded(&h).await;
    // About 140 KB once PostgreSQL writes both numbers out, so the SQL guard stops it before the
    // Rust size check can see it.
    let giant: Value = serde_json::from_str(r#"{"type":"number","minimum":1e70000,"maximum":1e70000}"#)
        .expect("giant schema");
    pin_schema(&h, &id, "giant-number", &giant, None).await;

    let listed = tools(&h, &id).await;
    let tool = listed
        .iter()
        .find(|t| t["tool_name"] == "giant-number")
        .expect("giant-number listed");
    assert_eq!(tool["input_schema"], Value::Null, "{tool}");
    assert_eq!(tool["input_schema_json"], Value::Null, "{tool}");
    assert_eq!(tool["schema_supported"], json!(false), "{tool}");
    assert!(
        tool["schema_error"]
            .as_str()
            .expect("schema_error string")
            .contains("64 KiB"),
        "{tool}"
    );

    let (s, v) = bulk(&h, &id, &revision, vec![reviewed("giant-number")]).await;
    assert_eq!(
        (s, v["error"]["field"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("/tools/0/tool_name")),
        "{v}"
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("64 KiB")),
        "{v}"
    );
    let one = json!({ "approved": true, "expected_sha256": sha("giant-number"), "expected_upstream_updated_at": revision });
    let (s, v) = h
        .admin(
            Method::PATCH,
            &format!("{BASE}/{id}/tools/giant-number"),
            Some(one),
        )
        .await;
    assert_eq!(
        (s, v["error"]["field"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("/approved")),
        "{v}"
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("64 KiB")),
        "{v}"
    );
    assert_eq!(approved_count(&h, &id).await, 0);
    cleanup(&h).await;
}

#[tokio::test]
async fn schema_over_64_kib_only_as_jsonb_text_is_still_supported() {
    let h = mcp_support::setup().await;
    let (id, revision) = seeded(&h).await;
    // About 57 KB as compact JSON and 76 KB as `jsonb::text`, with 19,003 nodes of the 20,000 allowed.
    let values = vec!["12"; 19_000].join(",");
    let spaced: Value =
        serde_json::from_str(&format!(r#"{{"type":"integer","enum":[{values}]}}"#)).expect("spaced schema");
    pin_schema(&h, &id, "spaced-enum", &spaced, None).await;

    let listed = tools(&h, &id).await;
    let tool = listed
        .iter()
        .find(|t| t["tool_name"] == "spaced-enum")
        .expect("spaced-enum listed");
    assert_eq!(tool["schema_supported"], json!(true), "{tool}");
    assert!(tool["input_schema_json"].is_string(), "{tool}");

    let (s, v) = bulk(&h, &id, &revision, vec![reviewed("spaced-enum")]).await;
    assert_eq!((s, &v), (StatusCode::OK, &json!({ "approved": 1 })), "{v}");
    assert_eq!(approved_count(&h, &id).await, 1);
    cleanup(&h).await;
}

#[tokio::test]
async fn annotations_over_8_kib_once_expanded_are_flagged_and_refused() {
    let h = mcp_support::setup().await;
    let (id, revision) = seeded(&h).await;
    let open = json!({ "type": "object" });
    // About 9 KB: past the 8 KiB limit but inside the 16 KiB the SQL guard reads. About 20 KB:
    // the SQL guard leaves it out.
    let mid: Value = serde_json::from_str(r#"{"a":1e9000}"#).expect("annotations");
    let big: Value = serde_json::from_str(r#"{"a":1e10000,"b":1e10000}"#).expect("annotations");
    pin_schema(&h, &id, "notes-mid", &open, Some(&mid)).await;
    pin_schema(&h, &id, "notes-big", &open, Some(&big)).await;

    let listed = tools(&h, &id).await;
    let find = |name: &str| listed.iter().find(|t| t["tool_name"] == name).expect("listed");
    for (name, omitted) in [("notes-mid", false), ("notes-big", true), ("good-a", false)] {
        let tool = find(name);
        assert_eq!(tool["annotations_omitted"], json!(omitted), "{tool}");
        assert_eq!(
            tool["annotations_json"].is_null(),
            omitted || name == "good-a",
            "{tool}"
        );
        let unsupported = name != "good-a";
        assert_eq!(tool["schema_supported"], json!(!unsupported), "{tool}");
        let error = tool["schema_error"].as_str().unwrap_or_default();
        assert_eq!(error.contains("8 KiB"), unsupported, "{tool}");
    }

    for name in ["notes-mid", "notes-big"] {
        let (s, v) = bulk(&h, &id, &revision, vec![reviewed(name)]).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("8 KiB")),
            "{v}"
        );
        let one = json!({ "approved": true, "expected_sha256": sha(name), "expected_upstream_updated_at": revision });
        let (s, v) = h
            .admin(Method::PATCH, &format!("{BASE}/{id}/tools/{name}"), Some(one))
            .await;
        assert_eq!(
            (s, v["error"]["field"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("/approved")),
            "{v}"
        );
        assert!(
            v["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("8 KiB")),
            "{v}"
        );
    }
    assert_eq!(approved_count(&h, &id).await, 0);
    cleanup(&h).await;
}

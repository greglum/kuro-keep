//! Tool names and pages: a tool named `sync` is approved and called like any other, results that
//! do not fit `CallToolResult` are failures, a schema that cannot be checked in full is never
//! approved or called, and `tools/list` pages through more tools than one page holds.

use super::*;

/// Grant every pinned tool of the upstream to the harness app and user, past the API.
async fn grant_every_tool(h: &Harness, id: &str) {
    for grants in [
        "INSERT INTO app_mcp_tool_grants (app_id, upstream_id, tool_name, granted_by)
         SELECT $2, $1, tool_name, $3 FROM mcp_upstream_tools WHERE upstream_id = $1",
        "INSERT INTO user_mcp_tool_grants (principal_id, upstream_id, tool_name, granted_by)
         SELECT $3, $1, tool_name, $3 FROM mcp_upstream_tools WHERE upstream_id = $1",
    ] {
        sqlx::query(grants)
            .bind(id)
            .bind(&h.app_id)
            .bind(h.user_id)
            .execute(&h.db)
            .await
            .expect("sql");
    }
}

/// Pin an approved tool past the API, with its schema and annotations as JSON text.
async fn pin_approved(h: &Harness, id: &str, name: &str, schema: &str, annotations: Option<&str>) {
    sqlx::query(
        "INSERT INTO mcp_upstream_tools
                (upstream_id, tool_name, input_schema, annotations, definition_sha256, approved, approved_sha256)
         VALUES ($1, $2, $3::jsonb, $4::jsonb, 'h', true, 'h')",
    )
    .bind(id)
    .bind(name)
    .bind(schema)
    .bind(annotations)
    .execute(&h.db)
    .await
    .expect("sql");
}

#[tokio::test]
async fn mcp_upstream_sync_named_tool_malformed_results_and_unchecked_schemas() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let id = format!("up-{}-o", tag(&h));
    register(&h, &id, format!("http://{addr}/odd")).await;
    let (s, v) = sync(&h, &id).await;
    assert_eq!((s, &v["sync"]["added"]), (StatusCode::OK, &json!(2)), "{v}");
    // `PATCH .../tools/sync` is the tool named `sync`, not a route of its own.
    ready(&h, &id, "sync").await;
    ready(&h, &id, "malformed").await;
    let (key_id, token) = h.create_key("odd", &["mcp.call"]).await;
    let v = call(&h, &token, &format!("upstream__{id}__sync"), json!({})).await;
    assert_eq!(v["result"]["content"][0]["text"], "called sync", "{v}");

    let malformed = format!("upstream__{id}__malformed");
    // A result that is not an object at all is refused as the exchange's own protocol error.
    for (kind, why) in [
        ("content", "malformed"),
        ("item", "malformed"),
        ("flag", "malformed"),
        ("missing", "malformed"),
        ("result", "protocol"),
    ] {
        let v = call(&h, &token, &malformed, json!({ "kind": kind })).await;
        let error = &v["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "upstream_failed", "{kind}: {v}");
        let message = format!("The upstream tool call failed ({why}).");
        assert_eq!(error["message"], message.as_str(), "{kind}");
        assert!(!v.to_string().contains(fixture::MARKER), "{kind}: {v}");
    }
    let outcomes: Vec<(String, i64)> = sqlx::query_as(
        "SELECT outcome, count(*) FROM resource_requests WHERE app_id = $1 AND resource_id = $2
          GROUP BY outcome ORDER BY outcome",
    )
    .bind(&h.app_id)
    .bind(format!("mcp:{id}"))
    .fetch_all(&h.db)
    .await
    .expect("sql");
    assert_eq!(
        outcomes,
        [("ok".to_owned(), 1), ("upstream_failed".to_owned(), 5)]
    );

    // A schema with a keyword that is not checked cannot be approved...
    let unchecked = r#"{"type":"object","properties":{"kind":{"type":"string","pattern":"^a"},"count":{"minimum":9007199254740993}}}"#;
    sqlx::query(
        "UPDATE mcp_upstream_tools SET input_schema = $2::jsonb, definition_sha256 = 'h2'
          WHERE upstream_id = $1 AND tool_name = 'malformed'",
    )
    .bind(&id)
    .bind(unchecked)
    .execute(&h.db)
    .await
    .expect("sql");
    let current = tool(&h, &id, "malformed").await;
    assert!(
        current["input_schema_json"]
            .as_str()
            .is_some_and(|schema| schema.contains("9007199254740993")),
        "{current}"
    );
    let body = json!({
        "approved": true, "expected_sha256": "h2",
        "expected_upstream_updated_at": current["upstream_updated_at"]
    });
    let (s, v) = set_approval(&h, &id, "malformed", body).await;
    assert_eq!(
        (s, &v["error"]["code"], &v["error"]["field"]),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!("validation_failed"),
            &json!("/approved")
        ),
        "{v}"
    );
    // ...and one approved past the API is refused before anything is sent.
    sqlx::query("UPDATE mcp_upstream_tools SET approved_sha256 = 'h2' WHERE upstream_id = $1")
        .bind(&id)
        .execute(&h.db)
        .await
        .expect("sql");
    let before = rec.total();
    let v = call(&h, &token, &malformed, json!({ "kind": "a" })).await;
    assert_eq!(v["error"]["code"], -32602, "{v}");
    let message = v["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("cannot be checked"), "{v}");
    assert_eq!(rec.total(), before);
    finish(&h, &[&key_id]).await;
}

#[tokio::test]
async fn mcp_upstream_tools_list_pages_through_every_authorized_tool() {
    let h = mcp_support::setup().await;
    let id = format!("up-{}-l", tag(&h));
    register(&h, &id, "http://127.0.0.1:9/mcp".into()).await;
    // More tools than two pages hold, granted past the API.
    sqlx::query(
        "INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, approved, approved_sha256)
         SELECT $1, 't' || lpad(n::text, 3, '0'), '{\"type\":\"object\"}', 'h', true, 'h'
           FROM generate_series(1, 450) n",
    )
    .bind(&id)
    .execute(&h.db)
    .await
    .expect("sql");
    grant_every_tool(&h, &id).await;
    let (key_id, token) = h.create_key("pages", &["mcp.call"]).await;
    let mut names = Vec::new();
    let mut cursor = Value::Null;
    let mut pages = 0;
    loop {
        let body =
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "cursor": cursor } });
        let (_, _, v) = h.mcp(&h.app_host, &token, body).await;
        let tools = v["result"]["tools"].as_array().expect("tools").clone();
        names.extend(
            tools
                .iter()
                .filter_map(|t| t["name"].as_str())
                .filter(|n| n.starts_with("upstream__"))
                .map(str::to_owned),
        );
        pages += 1;
        cursor = v["result"]["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(pages < 10, "pages never end: {v}");
    }
    assert_eq!(pages, 3);
    let want: Vec<String> = (1..=450).map(|n| format!("upstream__{id}__t{n:03}")).collect();
    assert_eq!(names, want, "every tool once, in order");
    for bad in [json!("sql__x"), json!(7), json!("upstream__\u{0}")] {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "cursor": bad } });
        let (_, _, v) = h.mcp(&h.app_host, &token, body).await;
        assert_eq!(v["error"]["code"], -32602, "{bad}: {v}");
    }
    finish(&h, &[&key_id]).await;
}

#[tokio::test]
async fn sync_refuses_a_tool_that_expands_past_its_size_limits_and_stores_nothing() {
    let h = mcp_support::setup().await;
    let (addr, _rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    // Small as sent, but `1e70000` as a schema and `1e9000` as annotations write out in full.
    for (case, label) in [("big-schema", "s"), ("big-notes", "n")] {
        let id = format!("up-{}-{label}", tag(&h));
        register(&h, &id, format!("http://{addr}/{case}")).await;
        let (s, v) = sync(&h, &id).await;
        assert_eq!(s, StatusCode::BAD_GATEWAY, "{case}: {v}");
        let message = v["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("storage size limit"), "{case}: {v}");
        let stored: i64 =
            sqlx::query_scalar("SELECT count(*) FROM mcp_upstream_tools WHERE upstream_id = $1")
                .bind(&id)
                .fetch_one(&h.db)
                .await
                .expect("sql");
        assert_eq!(stored, 0, "{case}");
    }
    finish(&h, &[]).await;
}

#[tokio::test]
async fn stored_definitions_past_the_size_caps_are_never_served() {
    let h = mcp_support::setup().await;
    let id = format!("up-{}-z", tag(&h));
    register(&h, &id, "http://127.0.0.1:9/mcp".into()).await;
    // Approved and granted past the API. `mid-*` are past the 64 KiB and 8 KiB caps but inside the
    // 128 KiB and 16 KiB SQL read caps (about 70 KB and 9 KB). `big-*` are past both (about 140 KB
    // and 20 KB).
    let open = r#"{"type":"object"}"#;
    let mid_schema = r#"{"type":"number","minimum":1e70000}"#;
    let big_schema = r#"{"type":"number","minimum":1e70000,"maximum":1e70000}"#;
    pin_approved(&h, &id, "fine", open, None).await;
    pin_approved(&h, &id, "mid-schema", mid_schema, None).await;
    pin_approved(&h, &id, "mid-notes", open, Some(r#"{"a":1e9000}"#)).await;
    pin_approved(&h, &id, "big-schema", big_schema, None).await;
    pin_approved(&h, &id, "big-notes", open, Some(r#"{"a":1e10000,"b":1e10000}"#)).await;
    grant_every_tool(&h, &id).await;
    let (key_id, token) = h.create_key("sizes", &["mcp.call"]).await;
    let names: Vec<_> = listed(&h, &token)
        .await
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(names, [format!("upstream__{id}__fine")]);
    for name in ["mid-schema", "mid-notes", "big-schema", "big-notes"] {
        assert_unknown(&call(&h, &token, &format!("upstream__{id}__{name}"), json!({})).await);
    }
    finish(&h, &[&key_id]).await;
}

#[tokio::test]
async fn pages_skip_tools_past_the_size_caps_and_stay_full() {
    let h = mcp_support::setup().await;
    let id = format!("up-{}-k", tag(&h));
    register(&h, &id, "http://127.0.0.1:9/mcp".into()).await;
    sqlx::query(
        "INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, approved, approved_sha256)
         SELECT $1, 't' || lpad(n::text, 3, '0'), '{\"type\":\"object\"}', 'h', true, 'h'
           FROM generate_series(1, 201) n",
    )
    .bind(&id)
    .execute(&h.db)
    .await
    .expect("sql");
    // Skipped tools: first, right at the page boundary (after `t200`), and last.
    let open = r#"{"type":"object"}"#;
    pin_approved(
        &h,
        &id,
        "mid-schema",
        r#"{"type":"number","minimum":1e70000}"#,
        None,
    )
    .await;
    pin_approved(&h, &id, "t200-mid-notes", open, Some(r#"{"a":1e9000}"#)).await;
    pin_approved(&h, &id, "u-mid-notes", open, Some(r#"{"a":1e9000}"#)).await;
    grant_every_tool(&h, &id).await;
    let (key_id, token) = h.create_key("full-pages", &["mcp.call"]).await;
    let mut pages = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let body =
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "cursor": cursor } });
        let (_, _, v) = h.mcp(&h.app_host, &token, body).await;
        let tools = v["result"]["tools"].as_array().expect("tools").clone();
        pages.push(
            tools
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>(),
        );
        cursor = v["result"]["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(pages.len() < 5, "pages never end: {v}");
    }
    let name = |n: usize| format!("upstream__{id}__t{n:03}");
    assert_eq!(pages.len(), 2, "{pages:?}");
    assert_eq!(pages[0], (1..=200).map(name).collect::<Vec<_>>());
    assert_eq!(pages[1], [name(201)]);
    finish(&h, &[&key_id]).await;
}

#[tokio::test]
async fn postgres_writes_numbers_out_the_length_the_size_check_counts() {
    let h = mcp_support::setup().await;
    let numbers = [
        "1e100",
        "1e40",
        "-1e-400",
        "1.50e2",
        "1.50e1",
        "0.001e3",
        "0.001e-10",
        "0e1000",
        "0e-10",
        "-0e-10",
        "123e-2",
    ];
    let lengths: Vec<i32> = sqlx::query_scalar(
        "SELECT octet_length((v::jsonb)::text) FROM unnest($1::text[]) WITH ORDINALITY AS u(v, n) ORDER BY n",
    )
    .bind(numbers.to_vec())
    .fetch_all(&h.db)
    .await
    .expect("sql");
    assert_eq!(lengths, [101, 41, 403, 3, 4, 1, 15, 1, 12, 12, 4]);
    finish(&h, &[]).await;
}

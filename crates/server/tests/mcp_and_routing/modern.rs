//! Modern MCP (`2026-07-28`) on the same `POST /mcp` and key as the legacy flow: per-request
//! metadata, mirrored headers, refusals before dispatch, and the Origin check.

use axum::http::StatusCode;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};

use crate::mcp_support::Harness;

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-03-26";

/// Label, request headers, body, expected HTTP status, expected JSON-RPC code.
type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, Value, StatusCode, i64);
/// Label, request headers, raw body, expected HTTP status, JSON-RPC code, and `id` member.
type RawCase<'a> = (
    &'a str,
    &'a [(&'a str, &'a str)],
    String,
    StatusCode,
    i64,
    Option<Value>,
);

/// A modern request body for `method` with `params` plus the required `_meta`.
fn body(id: i64, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo": { "name": "test-client", "version": "1.0.0" },
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

async fn sent(h: &Harness, tok: &str, headers: &[(&str, &str)], body: Value) -> (StatusCode, Value) {
    let (s, _, v) = h.mcp_with(&h.app_host, tok, headers, body).await;
    (s, v)
}

fn names(v: &Value) -> Vec<String> {
    v["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

async fn request_rows(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM resource_requests")
        .fetch_one(&h.db)
        .await
        .expect("count requests")
}

/// Disable or re-enable the principal that owns the harness keys.
async fn set_owner_disabled(h: &Harness, disabled: bool) {
    sqlx::query("UPDATE principals SET disabled_at = CASE WHEN $2 THEN now() END WHERE id = $1")
        .bind(h.user_id)
        .bind(disabled)
        .execute(&h.db)
        .await
        .expect("set disabled_at");
}

pub(super) async fn assert_modern_mcp(h: &Harness, tok_full: &str, tok_gen: &str) {
    let sql_tool = format!("sql__{}__lookup_item", h.sql_res_id);
    let model_tool = format!("model__{}", h.good_model_id);
    let sql_uri = format!("kurokeep://sql/{}", h.sql_res_id);
    let v_hdr = ("mcp-protocol-version", MODERN);

    // Discovery, then a legacy call on the same key: each request keeps its own era.
    let (s, hdrs, v) = h
        .mcp_with(
            &h.app_host,
            tok_full,
            &[v_hdr, ("mcp-method", "server/discover")],
            body(20, "server/discover", json!({})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "discover: {v}");
    assert_eq!(
        hdrs.get("mcp-protocol-version").and_then(|x| x.to_str().ok()),
        Some(MODERN)
    );
    let r = &v["result"];
    assert_eq!(r["supportedVersions"], json!([MODERN, LEGACY]));
    assert_eq!(
        (&r["resultType"], &r["ttlMs"], &r["cacheScope"]),
        (&json!("complete"), &json!(0), &json!("private"))
    );
    assert_eq!(
        r["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "kurokeep"
    );

    // A negotiated-down legacy client sends the legacy version header; it stays legacy.
    let (s, v) = sent(
        h,
        tok_full,
        &[("mcp-protocol-version", "2025-03-26")],
        json!({ "jsonrpc": "2.0", "id": 21, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        v["result"].get("resultType").is_none(),
        "legacy result shape: {v}"
    );
    assert!(names(&v).contains(&sql_tool));

    // Direct modern call with no discovery first.
    let (s, v) = sent(
        h,
        tok_full,
        &[v_hdr, ("mcp-method", "tools/call"), ("mcp-name", &sql_tool)],
        body(
            22,
            "tools/call",
            json!({ "name": sql_tool, "arguments": { "region": "north" } }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "modern call: {v}");
    assert_eq!(v["id"], 22);
    assert_eq!(
        (&v["result"]["resultType"], &v["result"]["isError"]),
        (&json!("complete"), &json!(false))
    );
    assert_eq!(
        v["result"]["structuredContent"]["rows"],
        json!([[1, "north", 42]])
    );
    assert!(
        v["result"].get("ttlMs").is_none(),
        "tool results carry no cache hints"
    );

    // Scoped visibility is unchanged in the modern era.
    let (_, v) = sent(
        h,
        tok_gen,
        &[v_hdr, ("mcp-method", "tools/list")],
        body(23, "tools/list", json!({})),
    )
    .await;
    assert_eq!(v["result"]["ttlMs"], 0);
    let gen_names = names(&v);
    assert!(gen_names.contains(&model_tool) && !gen_names.contains(&sql_tool));
    // An out-of-scope call is refused as invalid params: modern servers must not emit -32002.
    let (s, v) = sent(
        h,
        tok_gen,
        &[v_hdr, ("mcp-method", "tools/call"), ("mcp-name", &sql_tool)],
        body(
            25,
            "tools/call",
            json!({ "name": sql_tool, "arguments": { "region": "north" } }),
        ),
    )
    .await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (StatusCode::OK, &json!(-32602)),
        "scoped call: {v}"
    );

    // A URI outside the header-safe set travels in the Base64 sentinel form.
    let encoded = format!("=?base64?{}?=", B64.encode(&sql_uri));
    let (s, v) = sent(
        h,
        tok_full,
        &[v_hdr, ("mcp-method", "resources/read"), ("mcp-name", &encoded)],
        body(24, "resources/read", json!({ "uri": sql_uri })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "sentinel read: {v}");
    assert_eq!(v["result"]["cacheScope"], "private");

    // Refusals happen before any dispatch or reservation, preserve the id, and echo no values.
    let dispatches = h.rec.total();
    let rows = request_rows(h).await;
    let call = |id| {
        body(
            id,
            "tools/call",
            json!({ "name": model_tool, "arguments": { "prompt": "never sent" } }),
        )
    };
    let mut no_caps = call(30);
    no_caps["params"]["_meta"]
        .as_object_mut()
        .expect("meta")
        .remove("io.modelcontextprotocol/clientCapabilities");
    let mut future = call(31);
    future["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
    let list = |id| body(id, "tools/list", json!({}));
    let list_hdrs = vec![v_hdr, ("mcp-method", "tools/list")];
    let mut bool_id = list(0);
    bool_id["id"] = json!(true);
    let mut null_id = list(0);
    null_id["id"] = Value::Null;
    let mut numeric_jsonrpc = list(43);
    numeric_jsonrpc["jsonrpc"] = json!(2);
    let cases: Vec<Case<'_>> = vec![
        (
            "name mismatch",
            vec![v_hdr, ("mcp-method", "tools/call"), ("mcp-name", &sql_tool)],
            call(32),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "repeated name",
            vec![
                v_hdr,
                ("mcp-method", "tools/call"),
                ("mcp-name", &model_tool),
                ("mcp-name", &model_tool),
            ],
            call(33),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "method mismatch",
            vec![v_hdr, ("mcp-method", "tools/list"), ("mcp-name", &model_tool)],
            call(34),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "body metadata only, no headers",
            vec![],
            call(35),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "version mismatch",
            vec![
                ("mcp-protocol-version", "2099-01-01"),
                ("mcp-method", "tools/call"),
                ("mcp-name", &model_tool),
            ],
            call(36),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "no capabilities",
            vec![v_hdr, ("mcp-method", "tools/call"), ("mcp-name", &model_tool)],
            no_caps,
            StatusCode::BAD_REQUEST,
            -32602,
        ),
        (
            "unsupported version",
            vec![
                ("mcp-protocol-version", "2099-01-01"),
                ("mcp-method", "tools/call"),
                ("mcp-name", &model_tool),
            ],
            future,
            StatusCode::BAD_REQUEST,
            -32022,
        ),
        (
            "uri mismatch",
            vec![
                v_hdr,
                ("mcp-method", "resources/read"),
                ("mcp-name", "kurokeep://sql/other"),
            ],
            body(37, "resources/read", json!({ "uri": sql_uri })),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "name header without a body name",
            vec![v_hdr, ("mcp-method", "prompts/get"), ("mcp-name", "greeting")],
            body(42, "prompts/get", json!({})),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "name on a method without a name field",
            vec![v_hdr, ("mcp-method", "tools/list"), ("mcp-name", "example")],
            list(40),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "repeated name on a method without a name field",
            vec![
                v_hdr,
                ("mcp-method", "tools/list"),
                ("mcp-name", "a"),
                ("mcp-name", "a"),
            ],
            list(41),
            StatusCode::BAD_REQUEST,
            -32020,
        ),
        (
            "boolean id",
            list_hdrs.clone(),
            bool_id,
            StatusCode::BAD_REQUEST,
            -32600,
        ),
        (
            "null id is not a notification",
            list_hdrs.clone(),
            null_id,
            StatusCode::BAD_REQUEST,
            -32600,
        ),
        (
            "jsonrpc is not the string 2.0",
            list_hdrs.clone(),
            numeric_jsonrpc,
            StatusCode::BAD_REQUEST,
            -32600,
        ),
        (
            "legacy request naming an unserved revision",
            vec![("mcp-protocol-version", "2025-11-25")],
            json!({ "jsonrpc": "2.0", "id": 44, "method": "tools/list" }),
            StatusCode::BAD_REQUEST,
            -32022,
        ),
        (
            "modern initialize",
            vec![v_hdr, ("mcp-method", "initialize")],
            body(38, "initialize", json!({})),
            StatusCode::NOT_FOUND,
            -32601,
        ),
        (
            "modern ping",
            vec![v_hdr, ("mcp-method", "ping")],
            body(39, "ping", json!({})),
            StatusCode::NOT_FOUND,
            -32601,
        ),
    ];
    // Every row runs before any assertion, so one run shows every failing row.
    let mut failures = Vec::new();
    for (label, headers, req, status, code) in cases {
        // An id MCP does not allow cannot be echoed; a modern error then omits the member.
        let id = match &req["id"] {
            id @ (Value::String(_) | Value::Number(_)) => Some(id.clone()),
            _ => None,
        };
        let (s, v) = sent(h, tok_full, &headers, req).await;
        if (s, &v["error"]["code"], v.get("id")) != (status, &json!(code), id.as_ref()) {
            failures.push(format!("{label}: {s} {v}"));
        }
        let message = v["error"]["message"].as_str().unwrap_or("");
        if message.contains("never sent") || message.contains(&model_tool) {
            failures.push(format!("{label} echoed a value: {v}"));
        }
        if code == -32022 {
            let requested = headers
                .iter()
                .find(|(k, _)| *k == "mcp-protocol-version")
                .map(|(_, v)| *v);
            if v["error"]["data"] != json!({ "requested": requested, "supported": [MODERN, LEGACY] }) {
                failures.push(format!("{label} data: {v}"));
            }
        }
    }
    // A repeated envelope or `_meta` key is ambiguous, so it is refused before the era is read
    // from the body. Legacy keeps the old typed parser's answer (`200 -32700`, `id: null`);
    // modern headers get `400 -32600` with no `id`.
    let modern_list = list(48).to_string();
    let raw: [RawCase<'_>; 3] = [
        (
            "legacy repeated id",
            &[],
            r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#.to_owned(),
            StatusCode::OK,
            -32700,
            Some(Value::Null),
        ),
        (
            "modern repeated id",
            &list_hdrs,
            modern_list.replacen(r#""id":48"#, r#""id":48,"id":49"#, 1),
            StatusCode::BAD_REQUEST,
            -32600,
            None,
        ),
        (
            "modern repeated _meta",
            &list_hdrs,
            modern_list.replacen(r#""_meta":"#, r#""_meta":{},"_meta":"#, 1),
            StatusCode::BAD_REQUEST,
            -32600,
            None,
        ),
    ];
    for (label, headers, req, status, code, id) in raw {
        let (s, _, v) = h.mcp_raw(&h.app_host, tok_full, headers, &req).await;
        if (s, &v["error"]["code"], v.get("id")) != (status, &json!(code), id.as_ref()) {
            failures.push(format!("{label}: {s} {v}"));
        }
    }
    // A modern refusal from the key middleware also omits the id.
    let (s, v) = sent(h, "kkp_not_a_key", &list_hdrs, list(49)).await;
    if (s, &v["error"]["code"], v.get("id")) != (StatusCode::UNAUTHORIZED, &json!(-32001), None) {
        failures.push(format!("modern 401: {s} {v}"));
    }
    // A key middleware `403` (here a disabled owner) is empty for modern headers, which forbid
    // `-32002`; legacy keeps its `-32002` body with `id: null`.
    set_owner_disabled(h, true).await;
    let ping = json!({ "jsonrpc": "2.0", "id": 50, "method": "ping" });
    let legacy_403 = json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": -32002,
            "message": "The person this API key belongs to is disabled.",
            "data": { "code": "principal_disabled" },
        },
    });
    for (label, headers, req, want) in [
        ("modern disabled principal", &list_hdrs[..], list(50), Value::Null),
        ("legacy disabled principal", &[][..], ping, legacy_403),
    ] {
        let (s, v) = sent(h, tok_full, headers, req).await;
        if (s, &v) != (StatusCode::FORBIDDEN, &want) {
            failures.push(format!("{label}: {s} {v}"));
        }
    }
    set_owner_disabled(h, false).await;
    assert!(failures.is_empty(), "refusals:\n{}", failures.join("\n"));
    assert_eq!(
        h.rec.total(),
        dispatches,
        "a refused request reached the provider"
    );
    assert_eq!(
        request_rows(h).await,
        rows,
        "a refused request opened a request row"
    );

    // A present Origin must name this origin (DNS rebinding); either era. The refusal has an
    // empty body, so no -32002 reaches a modern client.
    let ping = json!({ "jsonrpc": "2.0", "id": 46, "method": "ping" });
    let same = format!("http://{}", h.app_host);
    for (origin, status) in [
        ("http://evil.example", StatusCode::FORBIDDEN),
        (same.as_str(), StatusCode::OK),
    ] {
        let (s, v) = sent(h, tok_full, &[("origin", origin)], ping.clone()).await;
        assert_eq!(s, status, "origin {origin}: {v}");
    }
    let (s, v) = sent(
        h,
        tok_full,
        &[
            v_hdr,
            ("mcp-method", "tools/list"),
            ("origin", "http://evil.example"),
        ],
        list(47),
    )
    .await;
    assert_eq!(
        (s, &v),
        (StatusCode::FORBIDDEN, &Value::Null),
        "modern origin: {v}"
    );
}

//! The exchange against the fixture upstream and the sync transaction against PostgreSQL.
//! Routes and authorization are covered by `mcp_upstreams` in the server tests.

#[allow(dead_code)]
#[path = "../../../fixtures/src/mcp.rs"]
mod fixture;
#[path = "../../../fixtures/src/serve.rs"]
mod serve;

use std::{path::Path, time::Duration};

use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Call, Failure, Mode, answer, client, load, store};
use crate::mcp_upstreams::Settings;

/// Discovery with a bearer credential in `dir`.
async fn discover(dir: &Path, url: String, allow_private_network: bool) -> Result<client::Found, Failure> {
    let secret = format!("file:{}/token", dir.display());
    let settings = Settings {
        endpoint_url: url,
        auth: serde_json::from_value(serde_json::json!({ "kind": "bearer", "secret": secret }))
            .expect("auth"),
        allow_private_network,
    };
    let limit = Duration::from_secs(1);
    let upstream = client::Upstream::new(&settings, dir, limit).await?;
    upstream.discover(tokio::time::Instant::now() + limit).await
}

#[tokio::test]
async fn sync_rolls_back_pins_and_revision_when_success_audit_fails() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    let actor = Uuid::new_v4();
    let url = kernel::test_db::create_isolated_database(&base, &format!("mw_sync_{}", actor.simple())).await;
    let db = PgPool::connect(&url).await.expect("connect to isolated database");
    kernel::MIGRATOR.run(&db).await.expect("migrations");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO principals (id, issuer, subject) VALUES ('{actor}', 'https://issuer.test', 'operator');
         INSERT INTO mcp_upstreams (id, display_name, endpoint_url, created_by, negotiated_protocol_version)
           VALUES ('up-a', 'A', 'https://upstream.test/mcp', '{actor}', '2025-11-25');
         INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, approved,
                                        approved_sha256, approved_by, approved_at)
           VALUES ('up-a', 'changed', '{{}}', 'old-hash', true, 'old-hash', '{actor}', now()),
                  ('up-a', 'gone', '{{}}', 'gone-hash', true, 'gone-hash', '{actor}', now());
         CREATE FUNCTION reject_sync_success() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'test sync audit failure'; END;
         $$;
         CREATE TRIGGER reject_sync_success BEFORE INSERT ON audit_events FOR EACH ROW
           WHEN (NEW.action = 'mcp_upstream.tools_sync' AND NEW.outcome = 'success')
           EXECUTE FUNCTION reject_sync_success()"
    )))
    .execute(&db)
    .await
    .expect("seed pins and failing audit trigger");

    let snapshot = "SELECT negotiated_protocol_version, sync_generation,
                           (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.tool_name)
                              FROM mcp_upstream_tools t WHERE t.upstream_id = u.id)
                      FROM mcp_upstreams u WHERE u.id = 'up-a'";
    let before: (String, i64, Value) = sqlx::query_as(snapshot)
        .fetch_one(&db)
        .await
        .expect("original state");
    let row = load(&db, "up-a").await.expect("load").expect("upstream");
    let found = client::Found {
        revision: "2026-07-28",
        pages: 2,
        tools: ["changed", "added"]
            .into_iter()
            .map(|name| {
                answer::Tool::read(&json!({"name": name, "inputSchema": {"type": "object"}})).expect("tool")
            })
            .collect(),
    };
    let call = Call {
        actor,
        request: Uuid::new_v4(),
        id: row.id.clone(),
        mode: Mode::Sync,
        gone: CancellationToken::new(),
    };
    let shutdown = CancellationToken::new();
    let failed = store::save(
        &db,
        &row,
        &found,
        &call,
        &shutdown,
        Instant::now(),
        &mut json!({}),
    )
    .await;
    assert_eq!(
        failed.expect_err("audit insert must fail the sync").code,
        kernel::Code::Internal
    );
    let after: (String, i64, Value) = sqlx::query_as(snapshot)
        .fetch_one(&db)
        .await
        .expect("rolled back state");
    assert_eq!(after, before);

    sqlx::query("DROP TRIGGER reject_sync_success ON audit_events")
        .execute(&db)
        .await
        .expect("allow success audits");
    let counts = store::save(
        &db,
        &row,
        &found,
        &call,
        &shutdown,
        Instant::now(),
        &mut json!({}),
    )
    .await
    .expect("retry without trigger");
    assert_eq!(
        counts,
        json!({"added": 1, "changed": 1, "removed": 1, "unapproved": 2})
    );
    let synced_gen: i64 = sqlx::query_scalar("SELECT sync_generation FROM mcp_upstreams WHERE id = 'up-a'")
        .fetch_one(&db)
        .await
        .expect("sync_generation after retry");
    assert_eq!(synced_gen, 1);
    let events: Vec<(Value, Value)> = sqlx::query_as(
        "SELECT detail - 'elapsed_ms', detail -> 'elapsed_ms' FROM audit_events
          WHERE action = 'mcp_upstream.tools_sync' AND outcome = 'success' AND target_kind = 'mcp_upstream'
            AND target_id = 'up-a' AND actor_principal = $1 AND request_id = $2",
    )
    .bind(call.actor)
    .bind(call.request)
    .fetch_all(&db)
    .await
    .expect("successful sync audit");
    let [(detail, elapsed_ms)] = events.as_slice() else {
        panic!("expected one success audit, got {events:?}");
    };
    assert!(elapsed_ms.is_u64());
    assert_eq!(
        *detail,
        json!({"pages": 2, "tools": 2, "added": 1, "changed": 1, "removed": 1, "unapproved": 2})
    );
}

#[tokio::test]
async fn stale_concurrent_sync_conflicts_without_overwriting_newer_catalog_or_approval() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    let actor = Uuid::new_v4();
    let url = kernel::test_db::create_isolated_database(&base, &format!("mw_sg_{}", actor.simple())).await;
    let db = PgPool::connect(&url).await.expect("connect");
    kernel::MIGRATOR.run(&db).await.expect("migrations");
    let old_sha = store::definition_sha256("old_tool", None, "", &json!({"type": "object"}), None);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO principals (id, issuer, subject) VALUES ('{actor}', 'https://issuer.test', 'op');
INSERT INTO mcp_upstreams (id, display_name, endpoint_url, created_by, negotiated_protocol_version)
VALUES ('up-a', 'A', 'https://upstream.test/mcp', '{actor}', '2025-11-25');
INSERT INTO mcp_upstream_tools (upstream_id, tool_name, input_schema, definition_sha256, approved, approved_sha256, approved_by, approved_at)
VALUES ('up-a', 'old_tool', '{{\"type\":\"object\"}}', '{old_sha}', true, '{old_sha}', '{actor}', now())"
    )))
    .execute(&db)
    .await
    .expect("seed");

    let r0 = load(&db, "up-a").await.expect("load").expect("upstream");
    assert_eq!(r0.sync_generation, 0);
    let tool =
        |n: &str| answer::Tool::read(&json!({"name": n, "inputSchema": {"type": "object"}})).expect("tool");
    let mk = || Call {
        actor,
        request: Uuid::new_v4(),
        id: "up-a".into(),
        mode: Mode::Sync,
        gone: CancellationToken::new(),
    };
    let stop = CancellationToken::new();
    let f_new = client::Found {
        revision: "2026-07-28",
        pages: 1,
        tools: vec![tool("old_tool"), tool("new_tool")],
    };
    let c_new = mk();
    let counts = store::save(&db, &r0, &f_new, &c_new, &stop, Instant::now(), &mut json!({}))
        .await
        .expect("newer sync");
    assert_eq!(
        counts,
        json!({"added": 1, "changed": 0, "removed": 0, "unapproved": 0})
    );
    let r1 = load(&db, "up-a").await.expect("reload").expect("upstream");
    assert_eq!((r1.sync_generation, &r1.updated_at), (1, &r0.updated_at));

    sqlx::query("UPDATE mcp_upstream_tools SET approved = true, approved_sha256 = definition_sha256, approved_by = $1, approved_at = now() WHERE upstream_id = 'up-a' AND tool_name = 'new_tool'")
        .bind(actor).execute(&db).await.expect("approve");

    let f_old = client::Found {
        revision: "2025-11-25",
        pages: 1,
        tools: vec![tool("old_tool")],
    };
    let (c_old, mut det) = (mk(), json!({}));
    let err = store::save(&db, &r0, &f_old, &c_old, &stop, Instant::now(), &mut det)
        .await
        .expect_err("conflict");
    assert_eq!(
        (err.code, det["reason"].as_str()),
        (kernel::Code::Conflict, Some("changed"))
    );

    let got: (bool, bool, Option<String>, i64, i64) = sqlx::query_as(
        "SELECT t.removed_upstream, t.approved, u.negotiated_protocol_version, u.sync_generation,
 (SELECT count(*) FROM audit_events WHERE action = 'mcp_upstream.tools_sync' AND outcome = 'success' AND request_id = $1)
 FROM mcp_upstreams u JOIN mcp_upstream_tools t ON t.upstream_id = u.id AND t.tool_name = 'new_tool' WHERE u.id = 'up-a'",
    )
    .bind(c_old.request).fetch_one(&db).await.expect("preserved");
    assert_eq!(got, (false, true, Some("2026-07-28".into()), 1, 0));
}

#[tokio::test]
async fn a_hostile_upstream_fails_bounded() {
    let dir = std::env::temp_dir().join(format!("mw-mcp-discovery-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("token"), "discovery-token-5d2e").expect("token");
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let found = discover(&dir, format!("http://{addr}/pages"), true)
        .await
        .expect("control");
    let names: Vec<_> = found.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!((names, found.pages), (vec!["alpha", "beta"], 2));

    // Counts include the `server/discover` probe. `slow` and `bulky` show that the deadline and the
    // byte limit cover the probe and the fallback together.
    for (case, want, calls) in [
        ("redirect", Failure::Http, 1),
        ("oversize", Failure::Unreadable, 1),
        ("bulky", Failure::Unreadable, 2),
        ("mismatch", Failure::Negotiation, 1),
        ("interim", Failure::Incomplete, 2),
        ("untyped", Failure::Incomplete, 2),
        ("old", Failure::Revision, 2),
        ("slow", Failure::Timeout, 4),
        ("cycle", Failure::Cursor, 6),
        ("bad-cursor", Failure::Cursor, 4),
        ("endless", Failure::Limit, 3 + client::MAX_PAGES),
        ("many", Failure::Limit, 4),
        ("long", Failure::Tool, 4),
        ("rpc-error", Failure::RpcError, 4),
        ("echo", Failure::CredentialEcho, 4),
    ] {
        let before = rec.total();
        let got = discover(&dir, format!("http://{addr}/{case}"), true).await;
        assert_eq!(got.err(), Some(want), "{case}");
        let seen = rec.all().split_off(before);
        assert!(seen.iter().all(|s| s.path == format!("/{case}")), "{seen:?}");
        assert_eq!(seen.len(), calls, "{case}: {seen:?}");
    }

    // A name that resolves to a refused address is refused before any connection.
    let before = rec.total();
    let got = discover(&dir, format!("https://localhost:{}/pages", addr.port()), false).await;
    assert_eq!(got.err(), Some(Failure::NotConnected));
    assert_eq!(rec.total(), before);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The answer to `server/discover` decides what is sent next, in this order. A modern exchange
/// mirrors the revision and method on every request and never echoes a session; a legacy one
/// sends `initialize` without modern headers and keeps its session for the pages.
#[tokio::test]
async fn the_probe_answer_decides_the_requests_that_follow() {
    let dir = std::env::temp_dir().join(format!("mw-mcp-probe-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("token"), "probe-token-7c1a").expect("token");
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("fixture");
    let legacy = [
        "server/discover",
        "initialize",
        "notifications/initialized",
        "tools/list",
    ];
    let paged = [legacy.as_slice(), &["tools/list"]].concat();
    for (case, want, sent) in [
        (
            "modern",
            Ok(("2026-07-28", 2)),
            &["server/discover", "tools/list", "tools/list"][..],
        ),
        ("pages", Ok(("2025-11-25", 2)), &paged[..]),
        ("kurokeep", Ok(("2025-11-25", 1)), &legacy[..]),
        ("dual", Ok(("2025-11-25", 1)), &legacy[..]),
        ("version", Err(Failure::Revision), &legacy[..1]),
        ("denied", Err(Failure::Http), &legacy[..1]),
    ] {
        let before = rec.total();
        let got = discover(&dir, format!("http://{addr}/{case}"), true).await;
        assert_eq!(got.map(|f| (f.revision, f.pages)), want, "{case}");
        let seen = rec.all().split_off(before);
        let methods: Vec<_> = seen.iter().map(|s| s.method.as_str()).collect();
        assert_eq!(methods, sent, "{case}");
        assert!(
            seen.iter()
                .all(|s| s.authorization.as_deref() == Some("Bearer probe-token-7c1a"))
        );
        let probe = &seen[0];
        let meta = &probe.params["_meta"];
        assert_eq!(probe.protocol.as_deref(), Some("2026-07-28"), "{case}");
        assert_eq!(probe.mcp_method.as_deref(), Some("server/discover"), "{case}");
        assert_eq!(
            meta["io.modelcontextprotocol/clientCapabilities"],
            serde_json::json!({})
        );
        for s in &seen[1..] {
            let modern = case == "modern";
            assert_eq!(s.mcp_method.is_some(), modern, "{case} {s:?}");
            assert_eq!(s.params["_meta"].is_object(), modern, "{case} {s:?}");
            let session = s.method != "initialize" && !modern;
            assert_eq!(s.session.is_some(), session, "{case} {s:?}");
        }
        if let Some(init) = seen.get(1).filter(|s| s.method == "initialize") {
            let offer = if case == "dual" {
                "2025-06-18"
            } else {
                "2025-11-25"
            };
            assert_eq!(init.params["protocolVersion"], offer, "{case}");
            assert_eq!(init.protocol, None, "{case}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Only HTTP 400 without a recognized modern error, HTTP 404 with an empty or non-JSON-RPC body
/// or a well-formed `-32601` to this request, and HTTP 200 with `-32601` or `-32602` to this
/// request lead to the legacy handshake. Every other answer stops the exchange.
#[test]
fn only_a_legacy_answer_leads_to_initialize() {
    use super::negotiate::{Era, classify};
    let legacy = Ok(Era::Legacy("2025-11-25"));
    let json = Some("application/json");
    let error = |id: &str, code: i64| {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":"x"}}}}"#)
    };
    let result = |r: &str| format!(r#"{{"jsonrpc":"2.0","id":4,"result":{r}}}"#);
    let tools = r#""supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}"#;
    for (status, media, body, want) in [
        (400, None, String::new(), legacy.clone()),
        (400, json, error("4", -32600), legacy.clone()),
        (400, json, error("null", -32021), Err(Failure::Negotiation)),
        (200, json, error("4", -32601), legacy.clone()),
        // The Python SDK's stateless JSON mode, which then negotiates 2025-03-26.
        (200, json, error("4", -32602), legacy.clone()),
        (200, json, error("null", -32601), Err(Failure::RpcError)),
        (200, json, error("null", -32602), Err(Failure::RpcError)),
        (200, json, error("4", -32600), Err(Failure::RpcError)),
        // An error must have an integer code and a string message to be read as one.
        (
            200,
            json,
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32601}}"#.to_owned(),
            Err(Failure::Malformed),
        ),
        (200, json, error("5", -32601), Err(Failure::Malformed)),
        (
            200,
            json,
            result(&format!(r#"{{"resultType":"complete",{tools}}}"#)),
            Ok(Era::Modern),
        ),
        // A modern reply must say it is complete; only a legacy one may leave it out.
        (
            200,
            json,
            result(&format!("{{{tools}}}")),
            Err(Failure::Incomplete),
        ),
        (
            200,
            json,
            result(&format!(r#"{{"resultType":"input_required",{tools}}}"#)),
            Err(Failure::Incomplete),
        ),
        (
            200,
            json,
            result(&format!(r#"{{"resultType":null,{tools}}}"#)),
            Err(Failure::Incomplete),
        ),
        (
            200,
            json,
            result(r#"{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{}}"#),
            Err(Failure::Revision),
        ),
        (200, Some("text/plain"), String::new(), Err(Failure::Malformed)),
        (401, None, String::new(), Err(Failure::Http)),
        (403, None, String::new(), Err(Failure::Http)),
        (404, json, error("4", -32601), legacy.clone()),
        (404, None, String::new(), legacy.clone()),
        (
            404,
            Some("text/html"),
            "<h1>Not Found</h1>".to_owned(),
            legacy.clone(),
        ),
        (404, json, error("null", -32601), Err(Failure::Http)),
        (404, json, error("4", -32600), Err(Failure::Http)),
        // A JSON-RPC answer that is not a well-formed one to this request is not a missing route.
        (404, json, error("5", -32601), Err(Failure::Malformed)),
        (
            404,
            json,
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32601}}"#.to_owned(),
            Err(Failure::Malformed),
        ),
        (405, None, String::new(), Err(Failure::Http)),
        (405, json, error("4", -32601), Err(Failure::Http)),
        (429, None, String::new(), Err(Failure::Http)),
        (503, None, String::new(), Err(Failure::Http)),
    ] {
        let got = classify(status, media, body.as_bytes(), 4, &["2025-11-25", "2025-06-18"]);
        assert_eq!(got, want, "{status} {body}");
    }
}

#[test]
fn only_a_whole_answer_to_this_request_is_read() {
    let read = |body: &str| answer::json(body.as_bytes(), 2).err();
    // Surrounding JSON whitespace is allowed; some encoders end with a newline.
    assert_eq!(
        read("\r\n {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\t \n"),
        None
    );
    for bad in [
        r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":"2","result":{}}"#,
        r#"{"id":2,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{},"error":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{"$serde_json::private::RawValue":"{}"}}"#,
        r#"[{"jsonrpc":"2.0","id":2,"result":{}}]"#,
    ] {
        assert_eq!(read(bad), Some(Failure::Malformed), "{bad}");
    }
    let cut = "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n";
    assert_eq!(
        answer::event_stream(cut.as_bytes(), 2).err(),
        Some(Failure::Malformed)
    );
}

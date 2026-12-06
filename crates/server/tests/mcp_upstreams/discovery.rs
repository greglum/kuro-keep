//! `POST /api/v1/admin/mcp-upstreams/{id}/discover`: the answer, the refusals that must reach no
//! upstream, and what a hostile upstream can put into an error body or an audit row. `.../sync`
//! also saves the revision hint, only for a whole list and the registration it was read from.

// `mcp_support` compiles the same scaffolding; the double needs it beside itself.
#[allow(dead_code)]
#[path = "../../../fixtures/src/mcp.rs"]
mod fixture;
#[allow(clippy::duplicate_mod)]
#[path = "../../../fixtures/src/serve.rs"]
mod serve;

use axum::{
    body::Body,
    http::{Request, header},
};

use super::*;

fn path(id: &str) -> String {
    format!("{BASE}/{id}/discover")
}

async fn discover(h: &Harness, id: &str) -> (StatusCode, Value) {
    h.admin(Method::POST, &path(id), None).await
}

/// Register an upstream on loopback that sends the bearer credential.
async fn register(h: &Harness, id: &str, url: String) {
    let file = secrets_dir(h).join("discovery-token");
    std::fs::write(&file, SECRET_VALUE).expect("write upstream secret");
    let body = json!({
        "id": id, "display_name": "Discovery", "endpoint_url": url, "allow_private_network": true,
        "auth": { "kind": "bearer", "secret": format!("file:{}", file.display()) }
    });
    let (s, v) = create(h, body).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

/// The audit rows after the registration's own, without the elapsed time.
async fn outcomes(h: &Harness, id: &str) -> Vec<Value> {
    let mut rows = audit(h, id).await.split_off(1);
    for row in &mut rows {
        if let Some(detail) = row[2].as_object_mut() {
            detail.remove("elapsed_ms");
        }
    }
    rows
}

async fn sync(h: &Harness, id: &str) -> (StatusCode, Value) {
    h.admin(Method::POST, &format!("{BASE}/{id}/sync"), None).await
}

async fn stored(h: &Harness, id: &str) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(m) FROM mcp_upstreams m WHERE id = $1")
        .bind(id)
        .fetch_one(&h.db)
        .await
        .expect("stored row")
}

/// A legacy upstream that answers the `server/discover` probe `400` (`pages`), a modern one, and
/// one that answers it `200` with `-32601` (`kurokeep`, like Kurokeep's own `/mcp`).
#[tokio::test]
async fn discovery_answers_both_pages_and_changes_nothing() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().unwrap())
        .await
        .expect("fixture");
    let (key_id, token) = h.create_key("discovery", &["model.generate", "sql.query"]).await;
    let list_tools = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let (_, _, mcp_before) = h.mcp(&h.app_host, &token, list_tools.clone()).await;
    let schema = json!({ "type": "object", "properties": {} });
    let alpha = json!({ "name": "alpha", "description": "First", "input_schema": schema });
    let beta = json!({ "name": "beta", "description": "Second", "input_schema": schema });
    let handshake = ["server/discover", "initialize", "notifications/initialized"];
    for (n, (case, revision, tools, sent)) in [
        (
            "pages",
            "2025-11-25",
            vec![alpha.clone(), beta.clone()],
            [&handshake[..], &["tools/list", "tools/list"]].concat(),
        ),
        (
            "modern",
            "2026-07-28",
            vec![alpha.clone(), beta.clone()],
            vec!["server/discover", "tools/list", "tools/list"],
        ),
        (
            "kurokeep",
            "2025-11-25",
            vec![alpha.clone()],
            [&handshake[..], &["tools/list"]].concat(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("up-{}-d{n}", tag(&h));
        let url = format!("http://{addr}/{case}");
        register(&h, &id, url.clone()).await;
        let before = stored(&h, &id).await;
        assert_eq!(
            before["negotiated_protocol_version"],
            Value::Null,
            "{case}: a new row is unknown"
        );
        let total = rec.total();

        let (s, v) = discover(&h, &id).await;
        assert_eq!(s, StatusCode::OK, "{case} {v}");
        let pages = sent.iter().filter(|m| **m == "tools/list").count();
        assert_eq!(
            v,
            json!({ "id": id, "protocol_version": revision, "pages": pages, "tools": tools }),
            "{case}"
        );
        let seen = rec.all().split_off(total);
        let methods: Vec<&str> = seen.iter().map(|s| s.method.as_str()).collect();
        assert_eq!(methods, sent, "{case}: nothing else contacts the upstream");
        let bearer = format!("Bearer {SECRET_VALUE}");
        assert!(
            seen.iter()
                .all(|s| s.authorization.as_deref() == Some(bearer.as_str())),
            "the stored credential is sent"
        );
        let attempt = json!({ "endpoint_url": url, "allow_private_network": true });
        let found = json!({ "pages": pages, "tools": tools.len() });
        assert_eq!(
            outcomes(&h, &id).await,
            vec![
                json!(["mcp_upstream.discover_attempt", "success", attempt]),
                json!(["mcp_upstream.discover", "success", found]),
            ],
            "{case}"
        );
        assert_eq!(stored(&h, &id).await, before, "{case}: discovery stores nothing");

        // A sync saves the revision without moving the approval fence.
        let (s, v) = sync(&h, &id).await;
        assert_eq!(
            (s, &v["protocol_version"]),
            (StatusCode::OK, &json!(revision)),
            "{case} {v}"
        );
        let synced = stored(&h, &id).await;
        assert_eq!(synced["negotiated_protocol_version"], revision, "{case}");
        assert_eq!(synced["updated_at"], before["updated_at"], "{case}");
    }
    // A name or `enabled` patch keeps the hint; a new credential or endpoint makes it unknown.
    let id = format!("up-{}-d0", tag(&h));
    let hint = |v: Value| v["negotiated_protocol_version"].clone();
    // `None` syncs again.
    for (body, want) in [
        (
            Some(json!({ "display_name": "Renamed", "enabled": true })),
            json!("2025-11-25"),
        ),
        (Some(json!({ "auth": { "kind": "none" } })), Value::Null),
        (None, json!("2025-11-25")),
        (
            Some(json!({ "endpoint_url": format!("http://{addr}/modern") })),
            Value::Null,
        ),
    ] {
        let (s, v) = match &body {
            Some(b) => patch(&h, &id, b.clone()).await,
            None => sync(&h, &id).await,
        };
        assert_eq!(s, StatusCode::OK, "{body:?} {v}");
        assert_eq!(hint(stored(&h, &id).await), want, "{body:?}");
    }
    let (_, _, mcp_after) = h.mcp(&h.app_host, &token, list_tools).await;
    assert_eq!(mcp_after, mcp_before, "discovery exposes nothing");
    let revoke = format!("/api/v1/admin/api-keys/{key_id}/revoke");
    let (s, v) = h.admin(Method::POST, &revoke, Some(json!({}))).await;
    assert!(s.is_success(), "revoke key: {s} {v}");
    cleanup(&h).await;
}

/// No capability, no CSRF token, a row that no longer passes the egress rules and a name that
/// resolves to a refused address: the upstream sees no connection.
#[tokio::test]
async fn refused_discovery_makes_no_connection() {
    let h = mcp_support::setup().await;
    let (addr, count) = counted_listener().await;
    let id = format!("up-{}-r", tag(&h));
    register(&h, &id, format!("http://{addr}/mcp")).await;

    let (token, csrf) = (format!("user-{}", tag(&h)), "user-csrf");
    sqlx::query(
        "INSERT INTO sessions (id, token_hash, principal_id, kind, host, csrf_token, expires_at)
         VALUES ($1, $2, $3, 'management', $4, $5, now() + interval '1 hour')",
    )
    .bind(sqlx::types::Uuid::new_v4())
    .bind(kernel::sha256_hex(&token))
    .bind(h.user_id)
    .bind(&h.mgmt_host)
    .bind(csrf)
    .execute(&h.db)
    .await
    .expect("user session");
    let user = format!("mw_session={token}");
    for (cookie, csrf, code) in [
        (&user, Some(csrf), "forbidden"),
        (&h.op_cookie, None, "csrf_failed"),
    ] {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(path(&id))
            .header(header::HOST, &h.mgmt_host)
            .header(header::ORIGIN, format!("http://{}", h.mgmt_host))
            .header(header::COOKIE, cookie)
            .extension(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                40002,
            ))));
        if let Some(csrf) = csrf {
            req = req.header("x-csrf-token", csrf);
        }
        let (s, _, body) = h.send(req.body(Body::empty()).expect("request")).await;
        let body: Value = serde_json::from_slice(&body).expect("error body");
        assert_refused((s, body), StatusCode::FORBIDDEN, code, None);
    }
    assert!(outcomes(&h, &id).await.is_empty(), "refused before the handler");

    // The API refuses such rows, so write them past it. `https` leaves only the address to refuse.
    let set = "UPDATE mcp_upstreams SET allow_private_network = false, endpoint_url = $2 WHERE id = $1";
    let by_name = format!("https://localhost:{}/mcp", addr.port());
    for (url, status, code) in [
        (
            format!("https://{addr}/mcp"),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (by_name.clone(), StatusCode::BAD_GATEWAY, "upstream_failed"),
    ] {
        sqlx::query(set)
            .bind(&id)
            .bind(url)
            .execute(&h.db)
            .await
            .expect("move row");
        assert_refused(discover(&h, &id).await, status, code, None);
    }
    let attempt = json!({ "endpoint_url": by_name, "allow_private_network": false });
    assert_eq!(
        outcomes(&h, &id).await,
        vec![
            json!(["mcp_upstream.discover", "refused", { "code": "validation_failed", "reason": "registration" }]),
            json!(["mcp_upstream.discover_attempt", "success", attempt]),
            json!(["mcp_upstream.discover", "refused", { "code": "upstream_failed", "reason": "not_connected" }]),
        ]
    );
    assert_untouched(addr, &count).await;
    cleanup(&h).await;
}

#[tokio::test]
async fn upstream_failures_leak_no_secret_or_payload() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().unwrap())
        .await
        .expect("fixture");
    for (n, (case, reason)) in [
        ("redirect", "http"),
        ("denied", "http"),
        ("version", "revision"),
        ("mismatch", "negotiation"),
        ("oversize", "unreadable"),
        ("cycle", "cursor"),
        ("rpc-error", "rpc_error"),
        ("echo", "credential_echo"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("up-{}-f{n}", tag(&h));
        register(&h, &id, format!("http://{addr}/{case}")).await;
        let body = discover(&h, &id).await;
        let text = body.1.to_string();
        assert_refused(body, StatusCode::BAD_GATEWAY, "upstream_failed", None);
        let rows = outcomes(&h, &id).await;
        let refused = json!({ "code": "upstream_failed", "reason": reason });
        assert_eq!(
            rows.last(),
            Some(&json!(["mcp_upstream.discover", "refused", refused])),
            "{case}"
        );
        let audited = Value::from(rows).to_string();
        for leak in [SECRET_VALUE, fixture::MARKER] {
            assert!(!text.contains(leak) && !audited.contains(leak), "{case}");
        }
        let seen = rec.all();
        assert!(
            seen.last().is_some_and(|s| s.path == format!("/{case}")),
            "{case} reached"
        );
        // A sync that fails, even after a good first page (`cycle`), saves no tool and no hint.
        assert_eq!(sync(&h, &id).await.0, StatusCode::BAD_GATEWAY, "{case}");
        let tools: i64 = sqlx::query_scalar("SELECT count(*) FROM mcp_upstream_tools WHERE upstream_id = $1")
            .bind(&id)
            .fetch_one(&h.db)
            .await
            .expect("tools");
        assert_eq!(tools, 0, "{case}");
        assert_eq!(
            stored(&h, &id).await["negotiated_protocol_version"],
            Value::Null,
            "{case}"
        );
    }
    assert!(
        rec.all().iter().all(|s| s.path != "/pages"),
        "no redirect followed"
    );
    cleanup(&h).await;
}

/// A change between the audited read and the first send stops the send. A trigger on this id's
/// attempt row makes the change inside that gap, every time.
#[tokio::test]
async fn a_row_changed_after_the_attempt_is_audited_sends_nothing() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().unwrap())
        .await
        .expect("fixture");
    let (id, name) = (format!("up-{}-c", tag(&h)), format!("move_{}", tag(&h)));
    register(&h, &id, format!("http://{addr}/pages")).await;
    let moved = format!("endpoint_url = 'http://{addr}/cycle'");
    for change in [
        moved.as_str(),
        "auth = '{\"kind\":\"none\"}'",
        "updated_at = updated_at + interval '1 second'",
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE OR REPLACE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN UPDATE mcp_upstreams SET {change} WHERE id = '{id}'; RETURN NEW; END $$;
             CREATE OR REPLACE TRIGGER {name} BEFORE INSERT ON audit_events FOR EACH ROW
             WHEN (NEW.target_id = '{id}' AND NEW.action = 'mcp_upstream.discover_attempt')
             EXECUTE FUNCTION {name}();"
        )))
        .execute(&h.db)
        .await
        .expect("change trigger");
        assert_refused(discover(&h, &id).await, StatusCode::CONFLICT, "conflict", None);
        let refused = json!({ "code": "conflict", "reason": "changed" });
        assert_eq!(
            outcomes(&h, &id).await.last(),
            Some(&json!(["mcp_upstream.discover", "refused", refused])),
            "{change}"
        );
    }
    assert_eq!(rec.total(), 0, "nothing was sent");
    let drop = format!("DROP TRIGGER {name} ON audit_events; DROP FUNCTION {name}();");
    sqlx::raw_sql(sqlx::AssertSqlSafe(drop))
        .execute(&h.db)
        .await
        .expect("drop trigger");

    // An endpoint edit made while a sync waits on the upstream's handshake wins: the sync saves
    // no tool and no hint against the changed registration.
    let id = format!("up-{}-h", tag(&h));
    register(&h, &id, format!("http://{addr}/hold")).await;
    let edit = async {
        while !rec
            .all()
            .iter()
            .any(|s| s.path == "/hold" && s.method == "initialize")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let moved = json!({ "endpoint_url": format!("http://{addr}/pages") });
        assert_eq!(patch(&h, &id, moved).await.0, StatusCode::OK);
        fixture::release(&rec);
    };
    let (synced, ()) = tokio::join!(sync(&h, &id), edit);
    assert_refused(synced, StatusCode::CONFLICT, "conflict", None);
    let row = stored(&h, &id).await;
    assert_eq!(row["negotiated_protocol_version"], Value::Null);
    let tools: i64 = sqlx::query_scalar("SELECT count(*) FROM mcp_upstream_tools WHERE upstream_id = $1")
        .bind(&id)
        .fetch_one(&h.db)
        .await
        .expect("tools");
    assert_eq!(tools, 0);
    cleanup(&h).await;
}

/// Two slow discoveries fill the limit. When their callers leave, both are stopped and audited,
/// and the places are free again.
#[tokio::test]
async fn concurrent_discoveries_are_limited_and_stop_with_their_callers() {
    let h = mcp_support::setup().await;
    let (addr, rec) = fixture::spawn("127.0.0.1:0".parse().unwrap())
        .await
        .expect("fixture");
    let ids = ["a", "b", "c"].map(|n| format!("up-{}-l{n}", tag(&h)));
    for (id, case) in ids.iter().zip(["slow", "slow", "pages"]) {
        register(&h, id, format!("http://{addr}/{case}")).await;
    }
    let running = async {
        while rec.all().iter().filter(|s| s.method == "tools/list").count() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        discover(&h, &ids[2]).await
    };
    let third = tokio::select! {
        _ = futures::future::select(Box::pin(discover(&h, &ids[0])), Box::pin(discover(&h, &ids[1]))) => {
            panic!("a slow discovery ended")
        }
        third = running => third,
    };
    assert_refused(third, StatusCode::SERVICE_UNAVAILABLE, "overloaded", None);
    assert!(rec.all().iter().all(|s| s.path == "/slow"));

    let freed = async {
        while discover(&h, &ids[2]).await.0 != StatusCode::OK {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for id in &ids[..2] {
            while outcomes(&h, id).await.len() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let refused = json!({ "code": "unavailable", "reason": "caller_gone" });
            assert_eq!(
                outcomes(&h, id).await[1],
                json!(["mcp_upstream.discover", "refused", refused])
            );
        }
    };
    tokio::time::timeout(Duration::from_secs(5), freed)
        .await
        .expect("places freed before the discovery limit");
    cleanup(&h).await;
}

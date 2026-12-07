//! Paid routes must withhold success and failover when PostgreSQL cannot confirm billing.

use std::{future::Future, panic::AssertUnwindSafe};

use axum::{body::to_bytes, http::StatusCode};
use futures::FutureExt;
use kernel::{api_key::ApiKeyAuth, authz::Operation, context::Principal};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::common::{
    Env,
    connections::{openai_server, store_server},
    env, key, unique,
};

async fn ready() -> Env {
    let e = env(|_| {}).await;
    e.budget(1_000_000, Some(1_000_000), 10).await;
    e
}

enum TransitionFault {
    Settle,
    Release,
    SkipDispatch,
    RevokeChain,
}

async fn fail_transition<T>(
    db: &PgPool,
    resource: &str,
    fault: TransitionFault,
    call: impl Future<Output = T>,
) -> T {
    assert!(kernel::id::is_valid_id(resource));
    let (states, before_raise) = match fault {
        TransitionFault::Settle => ("'settled'", ""),
        TransitionFault::Release => ("'released_no_charge'", ""),
        TransitionFault::SkipDispatch => (
            "'dispatched', 'released_no_charge'",
            "IF NEW.state = 'dispatched' THEN RETURN NULL; END IF;",
        ),
        TransitionFault::RevokeChain => (
            "'dispatched', 'released_no_charge'",
            "IF NEW.state = 'dispatched' THEN
                 UPDATE apps SET threads_generation = threads_generation + 1 WHERE id = NEW.app_id;
                 RETURN NEW;
             END IF;",
        ),
    };
    let ddl = format!(
        "CREATE FUNCTION test_block_paid_transition() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             {before_raise}
             RAISE EXCEPTION 'test blocked paid transition';
         END;
         $$;
         CREATE TRIGGER test_block_paid_transition BEFORE UPDATE ON paid_operations
         FOR EACH ROW WHEN (NEW.resource_id = '{resource}' AND NEW.state IN ({states}))
         EXECUTE FUNCTION test_block_paid_transition()"
    );
    let mut tx = db.begin().await.expect("trigger transaction");
    sqlx::raw_sql(AssertSqlSafe(ddl))
        .execute(&mut *tx)
        .await
        .expect("install scoped trigger");
    tx.commit().await.expect("commit trigger");

    // Env holds the shared DB lock, so clean up before resuming any panic from the call.
    let result = AssertUnwindSafe(call).catch_unwind().await;
    sqlx::raw_sql(
        "DROP TRIGGER IF EXISTS test_block_paid_transition ON paid_operations;
         DROP FUNCTION IF EXISTS test_block_paid_transition()",
    )
    .execute(db)
    .await
    .expect("drop trigger and function");
    match result {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn assert_unavailable_row(e: &Env, id: Uuid, billing_state: &str) {
    let (outcome, state): (String, String) = sqlx::query_as(
        "SELECT r.outcome, p.state FROM resource_requests r
         JOIN paid_operations p ON p.request_id = r.id WHERE r.id = $1",
    )
    .bind(id)
    .fetch_one(e.db())
    .await
    .expect("request outcome and billing state");
    assert_eq!(outcome, "unavailable");
    assert_eq!(state, billing_state);
}

fn unavailable(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "unavailable", "{body}");
}

#[tokio::test]
async fn thread_turn_fails_closed_when_lease_failure_release_cannot_be_confirmed() {
    let e = ready().await;
    sqlx::query("UPDATE apps SET store_threads = true WHERE id = $1")
        .bind(&e.app)
        .execute(e.db())
        .await
        .expect("enable threads");
    let res = unique("thread");
    e.create_resource(&res, "model", e.model_config(8)).await;
    e.grant(&res, "model.generate").await;
    let (status, body) = e
        .call(
            "POST",
            "/_mw/api/v1/threads",
            &[],
            json!({ "title": "Test thread" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let thread_id: Uuid = serde_json::from_value(body["id"].clone()).expect("thread id");

    // Claim the lease during paid admission, after the branch check has passed.
    assert!(kernel::id::is_valid_id(&res));
    let ddl = format!(
        "CREATE FUNCTION test_claim_thread_lease() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             UPDATE threads
                SET active_turn_id = gen_random_uuid(), active_turn_expires_at = now() + interval '5 minutes'
              WHERE id = '{thread_id}';
             RETURN NEW;
         END;
         $$;
         CREATE TRIGGER test_claim_thread_lease AFTER INSERT ON paid_operations
         FOR EACH ROW WHEN (NEW.resource_id = '{res}') EXECUTE FUNCTION test_claim_thread_lease()"
    );
    let mut tx = e.db().begin().await.expect("trigger transaction");
    sqlx::raw_sql(AssertSqlSafe(ddl))
        .execute(&mut *tx)
        .await
        .expect("install lease trigger");
    tx.commit().await.expect("commit lease trigger");

    let result = AssertUnwindSafe(async {
        let path = format!("/_mw/api/v1/threads/{thread_id}/turns");
        let turn = || async {
            e.call(
                "POST",
                &path,
                &[("idempotency-key", &key())],
                json!({ "resource": res, "content": "Test turn", "max_tokens": 16 }),
            )
            .await
        };

        let (status, body) = fail_transition(e.db(), &res, TransitionFault::Release, turn()).await;
        unavailable(status, &body);
        let id = e.only_op(&res).await;
        assert_eq!(body["error"]["request_id"], id.to_string());
        assert_unavailable_row(&e, id, "reserved").await;
        assert_eq!(e.rec.total(), 0);

        sqlx::query("UPDATE threads SET active_turn_id = NULL, active_turn_expires_at = NULL WHERE id = $1")
            .bind(thread_id)
            .execute(e.db())
            .await
            .expect("reset lease");
        let (status, body) = turn().await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "conflict", "{body}");
        let (state, outcome): (String, String) = sqlx::query_as(
            "SELECT p.state, r.outcome FROM paid_operations p
             JOIN resource_requests r ON r.id = p.request_id
             WHERE p.resource_id = $1 AND p.request_id <> $2",
        )
        .bind(&res)
        .bind(id)
        .fetch_one(e.db())
        .await
        .expect("second turn billing state and request outcome");
        assert_eq!(state, "released_no_charge");
        assert_eq!(outcome, "conflict");
        assert_eq!(e.rec.total(), 0);
    })
    .catch_unwind()
    .await;
    sqlx::raw_sql(
        "DROP TRIGGER IF EXISTS test_claim_thread_lease ON paid_operations;
         DROP FUNCTION IF EXISTS test_claim_thread_lease()",
    )
    .execute(e.db())
    .await
    .expect("drop lease trigger and function");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn embed_fails_closed_when_settlement_cannot_be_confirmed() {
    let e = ready().await;
    let res = unique("emb");
    e.create_resource(&res, "model", e.model_config(8)).await;
    e.grant(&res, "model.embed").await;
    let path = format!("/_mw/api/v1/models/{res}/embed");
    let idem = key();
    let headers = [("idempotency-key", idem.as_str())];
    let call = || e.call("POST", &path, &headers, json!({ "inputs": ["test"] }));

    let (status, body) = fail_transition(e.db(), &res, TransitionFault::Settle, call()).await;
    unavailable(status, &body);
    let id = e.only_op(&res).await;
    assert_eq!(body["error"]["request_id"], id.to_string());
    assert_unavailable_row(&e, id, "dispatched").await;
    assert_eq!(e.rec.total(), 1);

    let (status, body) = call().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["duplicate"], true);
    assert_eq!(body["billing_state"], "dispatched");
    assert_eq!(e.rec.total(), 1);

    let (status, body) = fail_transition(
        e.db(),
        &res,
        TransitionFault::SkipDispatch,
        e.embed(&res, &["test"]),
    )
    .await;
    unavailable(status, &body);
    let id = e.only_op(&res).await;
    assert_eq!(body["error"]["request_id"], id.to_string());
    assert_unavailable_row(&e, id, "reserved").await;
    assert_eq!(e.rec.total(), 1);
}

#[tokio::test]
async fn decide_fails_closed_when_settlement_cannot_be_confirmed() {
    let e = ready().await;
    let (origin, rec) = openai_server().await;
    let connection = unique("conn");
    let (status, body) = e
        .create_connection(json!({
            "id": connection, "display_name": "Connection", "protocol": "openai_compatible",
            "base_url": format!("{origin}/v1"), "allow_private_network": true
        }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let res = unique("dec");
    e.create_resource(
        &res,
        "model",
        json!({
            "connection": connection,
            "decide": { "model": "fixture-chat", "output": { "kind": "label", "labels": ["spam", "ham"] } },
            "pricing": { "input_micros_per_mtok": 1_000_000, "output_micros_per_mtok": 2_000_000 },
        }),
    )
    .await;
    e.grant(&res, "model.decide").await;
    let policy = unique("policy");
    let (status, body) = e
        .call(
            "POST",
            "/api/v1/admin/guardrails",
            &[],
            json!({
                "id": policy, "display_name": "Block spam", "app_id": e.app,
                "stage": "output", "action": "block",
                "rules": [{ "kind": "regex", "name": "spam", "pattern": "spam" }]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let path = format!("/_mw/api/v1/models/{res}/decide");
    let input = json!({ "input": r#"[[reply]]{"result":"spam"}"# });
    let idem = key();
    let (status, body) = fail_transition(
        e.db(),
        &res,
        TransitionFault::Settle,
        e.call("POST", &path, &[("idempotency-key", &idem)], input.clone()),
    )
    .await;
    unavailable(status, &body);
    let id = e.only_op(&res).await;
    assert_eq!(body["error"]["request_id"], id.to_string());
    assert_unavailable_row(&e, id, "dispatched").await;
    assert_eq!(rec.total(), 1);
    let hits = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM guardrail_hits WHERE policy_id = $1")
            .bind(&policy)
            .fetch_one(e.db())
    };
    assert_eq!(hits().await.expect("guardrail hits"), 0);

    // The same provider output hits the policy once settlement is allowed.
    let (status, body) = e
        .call("POST", &path, &[("idempotency-key", &key())], input.clone())
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "guardrail", "{body}");
    assert_eq!(hits().await.expect("guardrail hits"), 1);

    let (status, body) = fail_transition(
        e.db(),
        &res,
        TransitionFault::SkipDispatch,
        e.call("POST", &path, &[("idempotency-key", &key())], input),
    )
    .await;
    unavailable(status, &body);
    let id = e.only_op(&res).await;
    assert_eq!(body["error"]["request_id"], id.to_string());
    assert_unavailable_row(&e, id, "reserved").await;
    assert_eq!(rec.total(), 2);
}

#[tokio::test]
async fn managed_search_fails_closed_when_settlement_cannot_be_confirmed() {
    let e = ready().await;
    let (origin, rec) = store_server().await;
    let (connection, res) = (unique("conn"), unique("search"));
    let secret = e.secret_value("search-fixture", "search-fixture");
    let (status, body) = e
        .create_connection(json!({
            "id": connection, "display_name": "Connection", "protocol": "azure_ai_search",
            "preset": "azure_ai_search", "base_url": origin, "allow_private_network": true,
            "auth": { "kind": "api_key_header", "secret": secret }
        }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    e.create_resource(
        &res,
        "vector",
        json!({
            "connection": connection, "micros_per_query": 4000,
            "corpora": [{
                "id": "docs", "title": "Handbook", "collection": "docs",
                "fields": { "document": "doc_id", "title": "title", "source": "url", "text": "body" },
                "visibility": { "field": { "name": "visibility", "public": "corpus" } },
                "metadata": [{ "name": "year", "type": "number" }]
            }]
        }),
    )
    .await;
    e.grant(&res, "search.query").await;
    sqlx::query("INSERT INTO app_corpus_grants (app_id, resource_id, corpus) VALUES ($1, $2, 'docs')")
        .bind(&e.app)
        .bind(&res)
        .execute(e.db())
        .await
        .expect("app corpus grant");
    sqlx::query("INSERT INTO user_corpus_grants (principal_id, resource_id, corpus) VALUES ($1, $2, 'docs')")
        .bind(e.user)
        .bind(&res)
        .execute(e.db())
        .await
        .expect("user corpus grant");

    let path = format!("/_mw/api/v1/search/{res}/query");
    let idem = key();
    let (status, body) = fail_transition(
        e.db(),
        &res,
        TransitionFault::Settle,
        e.call(
            "POST",
            &path,
            &[("idempotency-key", &idem)],
            json!({
                "corpus": "docs", "query": "handbook", "k": 5
            }),
        ),
    )
    .await;
    unavailable(status, &body);
    let id = e.only_op(&res).await;
    assert_eq!(body["error"]["request_id"], id.to_string());
    assert_unavailable_row(&e, id, "dispatched").await;
    assert_eq!(rec.total(), 1);
}

fn assert_unavailable_stream(status: StatusCode, events: &[(String, Value)]) {
    assert_eq!(status, StatusCode::OK);
    assert!(events.iter().any(|(event, _)| event == "start"), "{events:?}");
    assert!(
        events
            .iter()
            .any(|(event, body)| event == "error" && body["code"] == "unavailable"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .all(|(event, _)| event != "usage" && event != "done"),
        "{events:?}"
    );
}

#[tokio::test]
async fn generate_records_unavailable_and_blocks_failover_when_ledger_unconfirmed() {
    let e = ready().await;
    let first = unique("gen");
    e.create_resource(&first, "model", e.model_config(8)).await;
    e.grant(&first, "model.generate").await;
    let prompt = "Test ledger confirmation";
    let (status, events, id) = fail_transition(
        e.db(),
        &first,
        TransitionFault::Settle,
        e.generate(&first, prompt),
    )
    .await;
    assert_unavailable_stream(status, &events);
    assert_unavailable_row(&e, id.expect("request id"), "dispatched").await;
    assert_eq!(e.rec.total(), 1);

    let (origin, backup_rec) = openai_server().await;
    let second = e
        .connected_model(
            json!({
                "id": unique("conn"), "display_name": "Backup", "protocol": "openai_compatible",
                "base_url": format!("{origin}/v1"), "allow_private_network": true
            }),
            json!({ "generate": { "model": "fixture-chat" }, "pricing": e.model_config(8)["pricing"] }),
        )
        .await;
    let route = unique("route");
    let (status, body) = e
        .call(
            "POST",
            "/api/v1/admin/routes",
            &[],
            json!({
                "id": route, "display_name": "Fallback", "app_id": e.app, "strategy": "failover",
                "targets": [{ "resource_id": first, "weight": 100 }, { "resource_id": second, "weight": 50 }]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Env injects auth context. Seed the referenced key row without minting a bearer secret.
    let api_key = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO api_keys (id, name, key_prefix, secret_hash, principal_id, app_id)
         VALUES ($1, 'Gateway test', concat('kkp_', left($1::uuid::text, 8)), repeat('0', 64), $2, $3)",
    )
    .bind(api_key)
    .bind(e.user)
    .bind(&e.app)
    .execute(e.db())
    .await
    .expect("key row");
    let auth = ApiKeyAuth {
        id: api_key,
        principal: Principal {
            id: e.user,
            issuer: "http://localhost:9090".into(),
            subject: e.user.to_string(),
            display_name: None,
            is_operator: false,
        },
        app_id: e.app.clone(),
        scopes: vec![Operation::ModelGenerate],
        tpm_limit: None,
        monthly_budget_micros: None,
    };
    let gateway = async |path, input| {
        let mut req = e.request("POST", path, false, &[("idempotency-key", &key())], input);
        req.extensions_mut().insert(Some(auth.clone()));
        let resp = e.send(req).await;
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1 << 22).await.expect("gateway body");
        (
            status,
            serde_json::from_slice::<Value>(&bytes).expect("gateway JSON"),
        )
    };

    let (status, events, id) = fail_transition(
        e.db(),
        &first,
        TransitionFault::SkipDispatch,
        e.generate(&first, prompt),
    )
    .await;
    // Native SSE exposes usage events. The gateway's failover behavior proves no_charge is false.
    assert_unavailable_stream(status, &events);
    assert_unavailable_row(&e, id.expect("request id"), "reserved").await;
    let (status, body) = fail_transition(
        e.db(),
        &first,
        TransitionFault::SkipDispatch,
        gateway(
            "/v1/chat/completions",
            json!({
                "model": route, "messages": [{ "role": "user", "content": prompt }], "max_tokens": 16
            }),
        ),
    )
    .await;
    unavailable(status, &body);
    let id =
        sqlx::query_scalar("SELECT id FROM resource_requests WHERE api_key_id = $1 AND resource_id = $2")
            .bind(api_key)
            .bind(&first)
            .fetch_one(e.db())
            .await
            .expect("first gateway attempt");
    assert_unavailable_row(&e, id, "reserved").await;
    assert_eq!(body["error"]["request_id"], id.to_string());
    assert_eq!(e.rec.total(), 1);
    assert_eq!(backup_rec.total(), 0);

    sqlx::query("UPDATE apps SET store_threads = true WHERE id = $1")
        .bind(&e.app)
        .execute(e.db())
        .await
        .expect("enable response storage");
    let (status, body) = gateway(
        "/v1/responses",
        json!({ "model": first, "input": prompt, "store": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = fail_transition(
        e.db(),
        &first,
        TransitionFault::RevokeChain,
        gateway(
            "/v1/responses",
            json!({ "model": first, "input": prompt, "previous_response_id": body["id"] }),
        ),
    )
    .await;
    unavailable(status, &body);
    let id = e.only_op(&first).await;
    assert_eq!(body["error"]["request_id"], id.to_string());
    assert_unavailable_row(&e, id, "dispatched").await;
    assert_eq!(e.rec.total(), 2);
}

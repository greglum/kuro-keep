use std::{future, sync::Arc};

use axum::{Json, Router, body::Bytes, routing::post};
use kernel::{Kernel, config::Config};
use sqlx::postgres::PgPoolOptions;
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle, time::timeout};

use super::*;
use crate::search::store::tests::corpus;

/// The store test corpus without the vector-store fields.
pub fn managed_corpus(collection: &str) -> StoreCorpus {
    let mut c = corpus(collection);
    c.vector_field = None;
    c.embedding_resource = None;
    c.embedding_model = None;
    c.model_version = None;
    c.dimension = None;
    c
}

fn wire(protocol: Protocol, base: &str) -> StoreWire {
    StoreWire {
        protocol,
        base_url: base.to_owned(),
        auth: crate::connection::Auth::default(),
        reach: crate::egress::Reach {
            allow_private: false,
            private_only: false,
        },
        api_version: None,
        region: Some("us-west-2".into()),
    }
}

fn config() -> Config {
    toml::from_str(
        "listen='127.0.0.1:0'\ndatabase_url='env:X'\nartifacts_dir='/tmp'\n\
         staging_dir='/tmp'\nconsole_dir='/tmp'\norigins=[]\n\
         [oidc]\nissuer='http://localhost'\nclient_id='t'",
    )
    .expect("config")
}

/// A call on a fresh wire to `base` (leaked: tests only).
pub(in crate::search) fn call<'a>(protocol: Protocol, base: &str, plan: &'a Plan<'a>) -> Call<'a> {
    let wire = Box::leak(Box::new(wire(protocol, base)));
    Call {
        wire,
        plan,
        query: "visitor hours",
        timeout: Duration::from_secs(1),
        secrets_dir: std::path::Path::new("/nonexistent"),
        fixtures: false,
    }
}

#[test]
fn managed_mappings_take_no_embedding_and_need_a_price() {
    let mut c = corpus("handbook");
    c.vector_field = None;
    let cfg = |c: &StoreCorpus, price: Option<i64>| VectorConfig {
        database_url: None,
        writer_database_url: None,
        schema: None,
        connection: Some("search".into()),
        micros_per_query: price,
        corpora: vec![c.clone()],
        max_matches: None,
    };
    assert!(
        check_for(&cfg(&c, Some(2_000)), Protocol::AzureAiSearch).is_err(),
        "embedding"
    );
    for f in [
        &mut c.embedding_resource,
        &mut c.embedding_model,
        &mut c.model_version,
    ] {
        *f = None;
    }
    c.dimension = None;
    check_for(&cfg(&c, Some(2_000)), Protocol::AzureAiSearch).expect("azure");
    assert!(
        check_for(&cfg(&c, None), Protocol::AzureAiSearch).is_err(),
        "price"
    );
    assert!(check_for(&cfg(&c, Some(-1)), Protocol::AzureAiSearch).is_err());
    assert!(
        check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).is_err(),
        "fields.text"
    );
    c.fields.text = None;
    check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).expect("vertex");
    assert!(
        check_for(&cfg(&c, Some(0)), Protocol::BedrockKb).is_err(),
        "kb id"
    );
    c.metadata[0].name = "structData.year".into();
    check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).expect("vertex takes structData.");
    c.metadata[0].name = "other.year".into();
    assert!(
        check_for(&cfg(&c, Some(0)), Protocol::VertexAiSearch).is_err(),
        "only structData."
    );
    c.metadata[0].name = "structData.year".into();
    assert!(
        check_for(&cfg(&c, Some(0)), Protocol::AzureAiSearch).is_err(),
        "vertex only"
    );
    c.metadata[0].name = "year".into();
    c.collection = "KB12345678".into();
    check_for(&cfg(&c, Some(0)), Protocol::BedrockKb).expect("bedrock");
}

#[tokio::test]
async fn invalid_managed_filters_fail_with_422_before_db_transaction() {
    use axum::http::StatusCode;
    use kernel::{
        config::{OriginConfig, OriginKind},
        context::RequestCtx,
    };

    use crate::search::filter::Op;

    // Lazy pool on an unreachable port proves `run` rejects before `db.begin()`.
    let db = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/x")
        .expect("lazy");
    let state = crate::state::Shared::new(Kernel {
        config: Arc::new(config()),
        db,
    });
    let id = Uuid::now_v7();
    let origin = OriginConfig {
        host: "a".into(),
        kind: OriginKind::App,
        app: Some("d".into()),
        public_url: "http://a".into(),
        login: None,
    };
    let ctx = RequestCtx {
        id,
        origin: Arc::new(origin),
        preview_label: None,
        client_ip: None,
        trace: kernel::trace_context::TraceContext::synthetic(),
    };
    let ask = Ask {
        ctx: &ctx,
        app: "d",
        principal: id,
        resource: "ms",
        op: Operation::SearchQuery,
        api_key_id: None,
        key_monthly_budget_micros: None,
        key_tpm_limit: None,
        route_id: None,
        parent_request_id: None,
    };
    let term = |op, val: &str| Checked {
        name: "team".into(),
        key: "team".into(),
        op,
        values: vec![serde_json::json!(val)],
    };
    for (protocol, t) in [
        (Protocol::AzureAiSearch, term(Op::In, "|,;~^`")),
        (Protocol::VertexAiSearch, term(Op::Eq, "bad\nvalue")),
    ] {
        let mut corpus = managed_corpus("docs");
        if protocol == Protocol::VertexAiSearch {
            corpus.fields.text = None;
        }
        let ready = Ready {
            key: IdemKey {
                raw: "v1.1.abcdefghijklmnop".into(),
                issued: 1,
            },
            queue: state.queue.clone().try_acquire_owned().expect("permit"),
            revision: 1,
            price: 4_000,
            query: "q".into(),
            k: 3,
            terms: vec![t],
            input_hash: "h".into(),
            restricted: Vec::new(),
            corpus: Box::new(corpus),
            wire: wire(protocol, ""),
            auth: super::AuthCtx {
                app: ask.app.into(),
                principal: ask.principal,
                resource: ask.resource.into(),
                op: ask.op,
                connection: "unused-connection".into(),
            },
            otel: crate::telemetry::record::SearchSpanCtx::new(
                &ask,
                &ctx.trace,
                "azure_ai_search",
                "docs",
                0,
            ),
        };
        let mut row = OpenRow::new(&state, id);
        let mut owned = false;
        let err = run(&state, &ask, ready, &mut row, &mut owned)
            .await
            .err()
            .expect("refused");
        row.disarm();
        assert_eq!(
            (err.code, err.code.status(), err.field.as_deref()),
            (
                Code::ValidationFailed,
                StatusCode::UNPROCESSABLE_ENTITY,
                Some("/filter")
            )
        );
    }
    let mut c = managed_corpus("KB12345678");
    c.fields.text = None;
    let t = [term(Op::In, "|,;~^`\n")];
    let p = Plan {
        corpus: &c,
        vector: &[],
        k: 3,
        terms: &t,
        restricted: &[],
    };
    validate_filter(Protocol::BedrockKb, &p).expect("bedrock accepts JSON strings");
    validate_filter(Protocol::AzureAiSearch, &Plan { terms: &[], ..p }).expect("azure ok");
    validate_filter(Protocol::VertexAiSearch, &Plan { terms: &[], ..p }).expect("vertex ok");
}

#[tokio::test]
async fn execute_call_respects_pre_send_cancel_and_in_flight_shutdown() {
    const CALL_TIMEOUT: Duration = Duration::from_secs(30);
    const PROMPT: Duration = Duration::from_secs(1);

    for expected in [Failure::ClientGone, Failure::ShutdownBeforeSend] {
        let gone = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let cancel = if expected == Failure::ClientGone {
            &gone
        } else {
            &shutdown
        };
        let (started, preparing) = oneshot::channel();
        let prepare = async {
            started.send(()).expect("prepare observer");
            future::pending::<Result<(), Failure>>().await
        };
        let call = execute_call(
            &gone,
            &shutdown,
            CALL_TIMEOUT,
            prepare,
            |()| -> future::Ready<Result<Vec<Hit>, Failure>> {
                panic!("send called after pre-send cancellation")
            },
        );
        let (result, ()) = tokio::join!(timeout(PROMPT, call), async {
            preparing.await.expect("prepare started");
            cancel.cancel();
        });
        assert_eq!(result.expect("prompt cancellation").err(), Some(expected));
    }

    let gone = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let (started, sending) = oneshot::channel();
    let (reply, answer) = oneshot::channel();
    let call = execute_call(
        &gone,
        &shutdown,
        CALL_TIMEOUT,
        future::ready(Ok(())),
        |()| async {
            started.send(()).expect("send observer");
            answer.await.expect("answer released");
            Ok(Vec::new())
        },
    );
    let (result, ()) = tokio::join!(timeout(PROMPT, call), async {
        sending.await.expect("send started");
        gone.cancel();
        tokio::task::yield_now().await;
        reply.send(()).expect("send still waiting after disconnect");
    });
    assert!(
        result
            .expect("send completed promptly")
            .expect("answer read")
            .is_empty()
    );

    let gone = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let (started, sending) = oneshot::channel();
    let call = execute_call(
        &gone,
        &shutdown,
        CALL_TIMEOUT,
        future::ready(Ok(())),
        |()| async {
            started.send(()).expect("send observer");
            future::pending().await
        },
    );
    let (result, ()) = tokio::join!(timeout(PROMPT, call), async {
        sending.await.expect("send started");
        shutdown.cancel();
    });
    assert_eq!(result.expect("prompt shutdown").err(), Some(Failure::Shutdown));
}

async fn reserved_search() -> (State, Uuid, Ready, TcpListener) {
    let url = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    kernel::test_db::create_database(&url, false).await;
    let db = PgPoolOptions::new().connect(&url).await.expect("test database");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let id = Uuid::now_v7();
    let app = id.simple().to_string();
    let price = 4_000_i64;
    sqlx::query(
        "WITH req AS (
            INSERT INTO resource_requests (id, app_id, principal_id, resource_id, operation, outcome)
            VALUES ($1, $2, $1, 'test-search', 'search.query', 'started')
            RETURNING id, app_id, principal_id, resource_id, operation
         )
         INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id,
             resource_revision, operation, period, state, est_tokens, est_cost_micros)
         SELECT id, app_id, principal_id, resource_id, 1, operation, CURRENT_DATE, 'reserved', 0, $3
         FROM req",
    )
    .bind(id)
    .bind(&app)
    .bind(price)
    .execute(&db)
    .await
    .expect("reserved search");

    let mut cfg = config();
    cfg.limits.sql_timeout_ms = 10_000;
    let state = crate::state::Shared::new(Kernel {
        config: Arc::new(cfg),
        db,
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("loopback listener");
    let mut wire = wire(
        Protocol::AzureAiSearch,
        &format!("http://{}", listener.local_addr().expect("address")),
    );
    wire.reach.allow_private = true;
    let ready = Ready {
        key: IdemKey {
            raw: "v1.1.abcdefghijklmnop".into(),
            issued: 1,
        },
        queue: state.queue.clone().try_acquire_owned().expect("permit"),
        revision: 1,
        price,
        query: "visitor hours".into(),
        k: 3,
        terms: Vec::new(),
        input_hash: "h".into(),
        restricted: Vec::new(),
        wire,
        corpus: Box::new(managed_corpus("docs")),
        otel: crate::telemetry::record::SearchSpanCtx {
            trace: kernel::trace_context::TraceContext::synthetic(),
            operation: "search.query",
            provider: "azure_ai_search",
            app_id: app.clone(),
            resource_id: "test-search".into(),
            corpus: "docs".into(),
            request_id: id,
            start_ns: 0,
        },
        auth: AuthCtx {
            app,
            principal: id,
            resource: "test-search".into(),
            op: Operation::SearchQuery,
            connection: "test-connection".into(),
        },
    };
    (state, id, ready, listener)
}

fn hold_search_response(listener: TcpListener) -> (JoinHandle<()>, Arc<Notify>, Arc<Notify>) {
    let request = Arc::new(Notify::new());
    let reply = Arc::new(Notify::new());
    let received = request.clone();
    let release = reply.clone();
    let app = Router::new().route(
        "/{*path}",
        post(move |_: Bytes| async move {
            received.notify_one();
            release.notified().await;
            Json(serde_json::json!({ "value": [] }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("loopback server") });
    (server, request, reply)
}

#[tokio::test]
async fn own_releases_without_charge_when_shutdown_before_dispatch() {
    let (state, id, ready, listener) = reserved_search().await;
    state.shutdown.cancel();
    let result = own(state.clone(), id, ready, CancellationToken::new()).await;
    assert_eq!(result.err().expect("shutdown error").code, Code::Unavailable);
    let row: (String, Option<String>, String) = sqlx::query_as(
        "SELECT p.state, p.unresolved_reason, r.outcome FROM paid_operations p
         JOIN resource_requests r ON r.id = p.request_id WHERE p.request_id = $1",
    )
    .bind(id)
    .fetch_one(&state.kernel.db)
    .await
    .expect("released operation");
    assert_eq!(row, ("released_no_charge".into(), None, "unavailable".into()));
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "no connection to loopback"
    );
}

#[tokio::test]
async fn own_marks_unresolved_shutdown_promptly_when_shutdown_during_read() {
    let (state, id, ready, listener) = reserved_search().await;
    let price = ready.price;
    let (server, request, reply) = hold_search_response(listener);
    let owner = tokio::spawn(own(state.clone(), id, ready, CancellationToken::new()));
    timeout(Duration::from_secs(5), request.notified())
        .await
        .expect("request received");
    state.shutdown.cancel();
    let result = timeout(Duration::from_secs(2), owner)
        .await
        .expect("prompt shutdown")
        .expect("owner task");
    server.abort();
    reply.notify_one();
    assert_eq!(result.err().expect("shutdown error").code, Code::Unavailable);
    let row: (String, String, i64, String) = sqlx::query_as(
        "SELECT p.state, p.unresolved_reason, p.est_cost_micros, r.outcome FROM paid_operations p
         JOIN resource_requests r ON r.id = p.request_id WHERE p.request_id = $1",
    )
    .bind(id)
    .fetch_one(&state.kernel.db)
    .await
    .expect("unresolved operation");
    assert_eq!(
        row,
        (
            "unresolved".into(),
            "shutdown".into(),
            price,
            "unavailable".into()
        )
    );
}

#[tokio::test]
async fn own_keeps_reading_and_settles_when_client_disconnects_after_send() {
    let (state, id, ready, listener) = reserved_search().await;
    let price = ready.price;
    let (server, request, reply) = hold_search_response(listener);
    let gone = CancellationToken::new();
    let owner = tokio::spawn(own(state.clone(), id, ready, gone.clone()));
    timeout(Duration::from_secs(5), request.notified())
        .await
        .expect("request received");
    gone.cancel();
    reply.notify_one();
    // Access is checked after settlement. This reservation has no access grants.
    let _ = timeout(Duration::from_secs(2), owner)
        .await
        .expect("owner finished")
        .expect("owner task");
    server.abort();
    let row: (String, i64) =
        sqlx::query_as("SELECT state, cost_micros FROM paid_operations WHERE request_id = $1")
            .bind(id)
            .fetch_one(&state.kernel.db)
            .await
            .expect("settled operation");
    assert_eq!(row, ("settled".into(), price));
}

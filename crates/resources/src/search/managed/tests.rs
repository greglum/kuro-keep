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
    use std::sync::Arc;

    use axum::http::StatusCode;
    use kernel::{Kernel, authz::Operation, config::*, context::RequestCtx};

    use crate::search::filter::Op;

    let cfg: Config = toml::from_str(
        "listen='127.0.0.1:0'\ndatabase_url='env:X'\nartifacts_dir='/tmp'\n\
         staging_dir='/tmp'\nconsole_dir='/tmp'\norigins=[]\n\
         [oidc]\nissuer='http://localhost'\nclient_id='t'",
    )
    .expect("config");
    // Lazy pool on an unreachable port proves `run` rejects before `db.begin()`.
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/x")
        .expect("lazy");
    let state = crate::state::Shared::new(Kernel {
        config: Arc::new(cfg),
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

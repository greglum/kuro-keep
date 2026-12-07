//! PostgreSQL tests for policy scope, shared compilation, and cache generation checks.

use std::{
    future::Future,
    sync::Arc,
    task::{Context, Waker},
};

use axum::extract::State as AxState;
use kernel::{
    ApiResult, Body, Code, Kernel, PathArgs,
    config::{Config, OriginConfig, OriginKind},
    context::{Operator, Principal, RequestCtx, Session, SessionAuth, SessionKind},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

use super::PolicyCache;
use crate::guardrails::{
    admin,
    engine::{EvalStage, GuardrailAction, PolicySpec},
};

impl PolicyCache {
    async fn policies(&self, db: &PgPool, app_id: &str, stage: EvalStage) -> ApiResult<Arc<[PolicySpec]>> {
        let policies = self.for_app(db, app_id).await?;
        Ok(match stage {
            EvalStage::Input => policies.input,
            EvalStage::Output => policies.output,
        })
    }
}

async fn pool() -> PgPool {
    let url = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    // A policy write advances the generation for every app in its database.
    let mut url = url::Url::parse(&url).expect("test database URL");
    url.set_path(&format!("/mw_policy_cache_{}", Uuid::now_v7().simple()));
    kernel::test_db::create_database(url.as_str(), false).await;
    let db = PgPoolOptions::new()
        .max_connections(4)
        .connect(url.as_str())
        .await
        .expect("connect test db");
    kernel::MIGRATOR.run(&db).await.expect("migrations");
    db
}

fn body<T: serde::de::DeserializeOwned>(v: Value) -> Body<T> {
    Body(serde_json::from_value(v).expect("body"))
}

fn own(list: &[PolicySpec], t: &str) -> Vec<String> {
    list.iter()
        .filter(|p| p.id.starts_with(t))
        .map(|p| p.id.clone())
        .collect()
}

async fn insert(db: &PgPool, id: &str, app: Option<&str>, stage: &str, priority: i32, enabled: bool) {
    sqlx::query(
        "INSERT INTO guardrail_policies (id, display_name, app_id, stage, action, priority, enabled, rules)
         VALUES ($1, $1, $2, $3, 'audit', $4, $5, $6)",
    )
    .bind(id)
    .bind(app)
    .bind(stage)
    .bind(priority)
    .bind(enabled)
    .bind(json!([{ "kind": "regex", "name": "never", "pattern": format!("zq{id}qz") }]))
    .execute(db)
    .await
    .expect("policy");
}

#[tokio::test]
async fn filters_by_scope_and_stage_and_serves_hits_from_memory() {
    let db = pool().await;
    let t = format!("pc{}", &Uuid::now_v7().simple().to_string()[20..]);
    let (x, y) = (format!("{t}-x"), format!("{t}-y"));
    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, 'X', true), ($2, 'Y', true)")
        .bind(&x)
        .bind(&y)
        .execute(&db)
        .await
        .expect("apps");
    insert(&db, &format!("{t}-g-in"), None, "input", 5, true).await;
    insert(&db, &format!("{t}-x-both"), Some(&x), "both", 1, true).await;
    insert(&db, &format!("{t}-x-off"), Some(&x), "both", 0, false).await;
    insert(&db, &format!("{t}-y-out"), Some(&y), "output", 5, true).await;

    let cache = PolicyCache::new();
    let in_x = cache.policies(&db, &x, EvalStage::Input).await.expect("in x");
    assert_eq!(own(&in_x, &t), [format!("{t}-x-both"), format!("{t}-g-in")]);
    let out_x = cache.policies(&db, &x, EvalStage::Output).await.expect("out x");
    assert_eq!(own(&out_x, &t), [format!("{t}-x-both")]);
    let in_y = cache.policies(&db, &y, EvalStage::Input).await.expect("in y");
    assert_eq!(own(&in_y, &t), [format!("{t}-g-in")]);
    let out_y = cache.policies(&db, &y, EvalStage::Output).await.expect("out y");
    assert_eq!(own(&out_y, &t), [format!("{t}-y-out")]);
    let in_other = cache
        .policies(&db, &format!("{t}-z"), EvalStage::Input)
        .await
        .expect("in z");
    assert_eq!(own(&in_other, &t), [format!("{t}-g-in")]);
    assert_eq!(cache.loads(), 3, "one policy read per app serves both stages");

    // Both apps share the compiled global policy.
    let again = cache.policies(&db, &x, EvalStage::Input).await.expect("again");
    assert!(Arc::ptr_eq(&in_x, &again));
    assert!(again.iter().all(|p| p.compiled_regex(0).is_some()));
    assert!(std::ptr::eq(
        in_x[1].compiled_regex(0).expect("global regex in x"),
        in_y[0].compiled_regex(0).expect("global regex in y"),
    ));
    assert_eq!(cache.loads(), 3);

    // Direct SQL writes advance the generation.
    let late = format!("{t}-late");
    insert(&db, &late, None, "input", 9, true).await;
    let fresh = cache.policies(&db, &x, EvalStage::Input).await.expect("fresh");
    assert_eq!(
        own(&fresh, &t),
        [format!("{t}-x-both"), format!("{t}-g-in"), late.clone()]
    );
    assert_eq!(cache.loads(), 4);

    sqlx::query("UPDATE guardrail_policies SET rules = '{}'::jsonb WHERE app_id = $1")
        .bind(&x)
        .execute(&db)
        .await
        .expect("malformed app policy");
    assert!(cache.policies(&db, &x, EvalStage::Input).await.is_err());
    let in_y = cache
        .policies(&db, &y, EvalStage::Input)
        .await
        .expect("unrelated app");
    assert_eq!(own(&in_y, &t), [format!("{t}-g-in"), format!("{t}-late")]);
}

#[tokio::test]
async fn admin_create_update_delete_advance_generation_on_commit() {
    let db = pool().await;
    let t = format!("pd{}", &Uuid::now_v7().simple().to_string()[20..]);
    let app = format!("{t}-app");
    let op_id = Uuid::now_v7();
    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, 'A', true)")
        .bind(&app)
        .execute(&db)
        .await
        .expect("app");
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1, 'https://issuer.test', $2, true)")
        .bind(op_id)
        .bind(&t)
        .execute(&db)
        .await
        .expect("operator");
    let cfg: Config = toml::from_str(
        "listen='127.0.0.1:0'\ndatabase_url='env:X'\nartifacts_dir='/tmp'\n\
         staging_dir='/tmp'\nconsole_dir='/tmp'\norigins=[]\n\
         [oidc]\nissuer='http://localhost'\nclient_id='t'",
    )
    .expect("config");
    let state = crate::state::Shared::new(Kernel {
        config: Arc::new(cfg),
        db: db.clone(),
    });
    let ctx = || RequestCtx {
        id: Uuid::now_v7(),
        origin: Arc::new(OriginConfig {
            host: "manage.test".into(),
            kind: OriginKind::Management,
            app: None,
            public_url: "http://manage.test".into(),
            login: None,
        }),
        preview_label: None,
        client_ip: None,
        trace: kernel::trace_context::TraceContext::synthetic(),
    };
    let operator = || {
        Operator(Session {
            id: Uuid::now_v7(),
            principal: Principal {
                id: op_id,
                issuer: "https://issuer.test".into(),
                subject: t.clone(),
                display_name: None,
                is_operator: true,
            },
            kind: SessionKind::Management,
            app_id: None,
            host: "manage.test".into(),
            csrf_token: String::new(),
            auth: SessionAuth::Cookie,
        })
    };
    let ids = |list: &[PolicySpec]| own(list, &t);
    let cache = &state.guardrail_cache;
    let id = format!("{t}-p");

    assert!(ids(&cache.policies(&db, &app, EvalStage::Output).await.expect("cold")).is_empty());
    let _created = admin::create(
        AxState(state.clone()),
        ctx(),
        operator(),
        body(
            json!({ "id": id, "display_name": "P", "app_id": app, "stage": "output", "action": "audit",
                     "rules": [{ "kind": "regex", "name": "n", "pattern": "zq-never-qz" }] }),
        ),
    )
    .await
    .expect("create");
    let created = cache
        .policies(&db, &app, EvalStage::Output)
        .await
        .expect("created");
    assert_eq!(ids(&created), std::slice::from_ref(&id));

    let _updated = admin::update(
        AxState(state.clone()),
        ctx(),
        operator(),
        PathArgs(id.clone()),
        body(json!({ "stage": "input" })),
    )
    .await
    .expect("update");
    assert!(ids(&cache.policies(&db, &app, EvalStage::Output).await.expect("out")).is_empty());
    assert_eq!(
        ids(&cache.policies(&db, &app, EvalStage::Input).await.expect("in")),
        std::slice::from_ref(&id)
    );

    let _removed = admin::remove(AxState(state.clone()), ctx(), operator(), PathArgs(id.clone()))
        .await
        .expect("remove");
    assert!(
        ids(&cache
            .policies(&db, &app, EvalStage::Input)
            .await
            .expect("removed"))
        .is_empty()
    );
    assert_eq!(cache.loads(), 4, "each admin commit forced exactly one reload");
}

#[tokio::test]
async fn stale_cold_load_cannot_replace_a_newer_generation() {
    let db = pool().await;
    let cache = PolicyCache::new();
    let app = "app";
    insert(&db, "policy", None, "input", 1, true).await;
    let stale = cache.load(&db, app).await.expect("read old snapshot");
    assert_eq!(stale.policies.input[0].action, GuardrailAction::Audit);

    sqlx::query("UPDATE guardrail_policies SET action = 'block' WHERE id = 'policy'")
        .execute(&db)
        .await
        .expect("tighten policy");
    let current = cache
        .policies(&db, app, EvalStage::Input)
        .await
        .expect("new snapshot");
    assert_eq!(current[0].action, GuardrailAction::Block);
    let err = cache.publish(app, stale).expect_err("stale publication");
    assert_eq!(err.code, Code::Unavailable);
    let again = cache
        .policies(&db, app, EvalStage::Input)
        .await
        .expect("cache hit");
    assert!(Arc::ptr_eq(&current, &again));
}

#[tokio::test]
async fn queued_cold_load_reads_the_new_generation() {
    let db = pool().await;
    let cache = PolicyCache::new();
    insert(&db, "policy", None, "input", 1, true).await;
    let generation = sqlx::query_scalar("SELECT generation FROM guardrail_policy_generation WHERE id = 1")
        .fetch_one(&db)
        .await
        .expect("initial generation");
    let held = cache.load_lock.lock().await;
    let first = cache.for_app_at(&db, "app", generation);
    let second = cache.for_app_at(&db, "app", generation);
    tokio::pin!(first, second);
    {
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
    }

    sqlx::query("UPDATE guardrail_policies SET action = 'block' WHERE id = 'policy'")
        .execute(&db)
        .await
        .expect("tighten policy");
    let generation = sqlx::query_scalar("SELECT generation FROM guardrail_policy_generation WHERE id = 1")
        .fetch_one(&db)
        .await
        .expect("fresh generation");
    drop(cache.version(generation).expect("observe newer generation"));
    drop(held);

    let (first, second) = tokio::join!(first, second);
    let first = first.expect("first policies");
    let second = second.expect("second policies");
    assert_eq!(first.input[0].action, GuardrailAction::Block);
    assert!(Arc::ptr_eq(&first.input, &second.input));
    assert_eq!(cache.loads(), 1, "waiters share the refreshed snapshot");
}

#[tokio::test]
async fn warm_cache_refuses_a_regressed_generation() {
    let db = pool().await;
    let cache = PolicyCache::new();
    insert(&db, "policy", None, "input", 1, true).await;
    cache.for_app(&db, "app").await.expect("warm cache");

    sqlx::query("UPDATE guardrail_policy_generation SET generation = generation - 1 WHERE id = 1")
        .execute(&db)
        .await
        .expect("regress generation");
    let err = cache.for_app(&db, "app").await.expect_err("regressed generation");
    assert_eq!(err.code, Code::Unavailable);
    assert_eq!(cache.loads(), 1, "regression must fail before a policy read");
}

#[tokio::test]
async fn warm_cache_refuses_request_when_generation_read_fails() {
    let db = pool().await;
    let cache = PolicyCache::new();
    let app = "app";
    cache
        .policies(&db, app, EvalStage::Input)
        .await
        .expect("warm cache");

    db.close().await;
    let err = cache
        .policies(&db, app, EvalStage::Input)
        .await
        .expect_err("unavailable generation");
    assert_eq!(err.code, Code::Unavailable);
}

#[tokio::test]
async fn concurrent_cold_loads_coalesce_into_single_load() {
    let db = pool().await;
    let cache = PolicyCache::new();
    let (first, second, third) = tokio::join!(
        cache.policies(&db, "app", EvalStage::Input),
        cache.policies(&db, "app", EvalStage::Input),
        cache.policies(&db, "app", EvalStage::Input),
    );
    let first = first.expect("first load");
    assert!(Arc::ptr_eq(&first, &second.expect("second load")));
    assert!(Arc::ptr_eq(&first, &third.expect("third load")));
    assert_eq!(cache.loads(), 1);
}

#[tokio::test]
async fn canceled_admin_handler_still_commits_and_advances_generation() {
    let db = pool().await;
    let t = format!("pc{}", &Uuid::now_v7().simple().to_string()[20..]);
    let app = format!("{t}-app");
    let id = format!("{t}-canceled");
    sqlx::query("INSERT INTO apps (id, display_name, enabled) VALUES ($1, 'A', true)")
        .bind(&app)
        .execute(&db)
        .await
        .expect("app");
    let cfg: Config = toml::from_str(
        "listen='127.0.0.1:0'\ndatabase_url='env:X'\nartifacts_dir='/tmp'\n\
         staging_dir='/tmp'\nconsole_dir='/tmp'\norigins=[]\n\
         [oidc]\nissuer='http://localhost'\nclient_id='t'",
    )
    .expect("config");
    let state = crate::state::Shared::new(Kernel {
        config: Arc::new(cfg),
        db: db.clone(),
    });

    assert!(
        own(
            &state
                .guardrail_cache
                .policies(&db, &app, EvalStage::Input)
                .await
                .expect("warm"),
            &t
        )
        .is_empty()
    );

    let mut tx = db.begin().await.expect("tx");
    sqlx::query(
        "INSERT INTO guardrail_policies (id, display_name, app_id, stage, action, priority, enabled, rules)
         VALUES ($1, 'Canceled', $2, 'input', 'block', 1, true, '[]'::jsonb)",
    )
    .bind(&id)
    .bind(&app)
    .execute(&mut *tx)
    .await
    .expect("insert");

    {
        let fut = admin::commit_policy_write(&state, tx);
        tokio::pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        let _ = fut.as_mut().poll(&mut cx);
        // Dropping `fut` simulates an HTTP timeout canceling the handler mid-commit.
    }

    state.tracker.close();
    state.tracker.wait().await;

    let loaded = state
        .guardrail_cache
        .policies(&db, &app, EvalStage::Input)
        .await
        .expect("reloaded");
    assert_eq!(own(&loaded, &t), [id]);

    sqlx::query("DELETE FROM guardrail_policies WHERE id LIKE $1 || '-%'")
        .bind(&t)
        .execute(&db)
        .await
        .expect("cleanup");
}

//! Real-Postgres tests for the compiled policy cache: scope and stage filtering, cache hits that
//! skip both the query and regex compilation, and exact invalidation on admin commits.
//!
//! The database is shared with other lib tests, so every row uses a unique prefix, global rows are
//! input-only `audit` policies whose pattern cannot match, and assertions look only at own rows.

use std::sync::Arc;

use axum::extract::State as AxState;
use kernel::{
    Body, Kernel, PathArgs,
    config::{Config, OriginConfig, OriginKind},
    context::{Operator, Principal, RequestCtx, Session, SessionKind},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

use super::PolicyCache;
use crate::guardrails::{
    admin,
    engine::{EvalStage, PolicySpec},
};

async fn pool() -> PgPool {
    let url = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    kernel::test_db::create_database(&url, false).await;
    let db = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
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
    assert_eq!(cache.loads(), 1, "one query serves every scope and stage");

    // A hit returns the same compiled specs: no query and no regex compilation.
    let again = cache.policies(&db, &x, EvalStage::Input).await.expect("again");
    assert!(Arc::ptr_eq(&in_x, &again));
    assert!(again.iter().all(|p| p.compiled_regex(0).is_some()));
    assert_eq!(cache.loads(), 1);

    // A write that skips the admin routes stays unseen until invalidation.
    let late = format!("{t}-late");
    insert(&db, &late, None, "input", 9, true).await;
    let stale = cache.policies(&db, &x, EvalStage::Input).await.expect("stale");
    assert!(!own(&stale, &t).contains(&late));
    cache.invalidate();
    let fresh = cache.policies(&db, &x, EvalStage::Input).await.expect("fresh");
    assert_eq!(
        own(&fresh, &t),
        [format!("{t}-x-both"), format!("{t}-g-in"), late]
    );
    assert_eq!(cache.loads(), 2);

    sqlx::query("DELETE FROM guardrail_policies WHERE id LIKE $1 || '-%'")
        .bind(&t)
        .execute(&db)
        .await
        .expect("cleanup");
}

#[tokio::test]
async fn admin_create_update_delete_invalidate_on_commit() {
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

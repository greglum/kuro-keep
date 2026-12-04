//! Real-Postgres tests for the compiled policy cache: scope and stage filtering, cache hits that
//! skip both the query and regex compilation, and exact invalidation on admin commits.
//!
//! The database is shared with other lib tests, so every row uses a unique prefix, global rows are
//! input-only `audit` policies whose pattern cannot match, and assertions look only at own rows.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Waker},
};

use axum::extract::State as AxState;
use kernel::{
    Body, Code, Kernel, PathArgs,
    config::{Config, OriginConfig, OriginKind},
    context::{Operator, Principal, RequestCtx, Session, SessionKind},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::Notify;
use uuid::Uuid;

use super::{PolicyCache, Snapshot};
use crate::guardrails::{
    admin,
    engine::{EvalStage, GuardrailAction, GuardrailStage, PolicySpec},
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

fn spec(id: &str) -> PolicySpec {
    PolicySpec::new(
        id.to_owned(),
        id.to_owned(),
        GuardrailStage::Input,
        GuardrailAction::Block,
        true,
        Vec::new(),
        None,
    )
}

#[tokio::test]
async fn snapshot_retries_on_generation_mismatch_and_fails_closed_when_exhausted() {
    let cache = PolicyCache::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = cache
        .snapshot_with(|gen_id| {
            let n = attempts.fetch_add(1, Ordering::AcqRel) + 1;
            if n == 1 {
                cache.invalidate();
            }
            async move {
                let id = if n == 1 { "stale" } else { "fresh" };
                Ok(Snapshot::build(gen_id, vec![(None, spec(id))]))
            }
        })
        .await
        .expect("reloaded after mismatch");
    assert_eq!(attempts.load(Ordering::Acquire), 2);
    assert_eq!(
        seen.select("any", EvalStage::Input)
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        ["fresh"]
    );
    let cached = cache
        .snapshot_with(|_| async { panic!("must serve installed fresh snapshot") })
        .await
        .expect("cached");
    assert!(Arc::ptr_eq(&seen, &cached));

    let storm = PolicyCache::new();
    let storm_attempts = Arc::new(AtomicUsize::new(0));
    let err = match storm
        .snapshot_with(|gen_id| {
            storm_attempts.fetch_add(1, Ordering::AcqRel);
            storm.invalidate();
            async move { Ok(Snapshot::build(gen_id, Vec::new())) }
        })
        .await
    {
        Ok(_) => panic!("continuous invalidation must fail closed"),
        Err(e) => e,
    };
    assert_eq!(err.code, Code::Unavailable);
    assert_eq!(storm_attempts.load(Ordering::Acquire), super::MAX_LOAD_ATTEMPTS);
}

#[tokio::test]
async fn concurrent_cold_loads_coalesce_into_single_load() {
    let cache = Arc::new(PolicyCache::new());
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let c0 = Arc::clone(&cache);
    let a0 = Arc::clone(&attempts);
    let e0 = Arc::clone(&entered);
    let r0 = Arc::clone(&release);
    let first = tokio::spawn(async move {
        c0.snapshot_with(|gen_id| {
            a0.fetch_add(1, Ordering::AcqRel);
            e0.notify_one();
            let release_wait = Arc::clone(&r0);
            async move {
                release_wait.notified().await;
                Ok(Snapshot::build(gen_id, vec![(None, spec("p1"))]))
            }
        })
        .await
    });

    entered.notified().await;
    let mut waiters = Vec::new();
    for _ in 0..7 {
        let c = Arc::clone(&cache);
        let a = Arc::clone(&attempts);
        waiters.push(tokio::spawn(async move {
            c.snapshot_with(|gen_id| {
                a.fetch_add(1, Ordering::AcqRel);
                async move { Ok(Snapshot::build(gen_id, Vec::new())) }
            })
            .await
        }));
    }
    tokio::task::yield_now().await;
    release.notify_one();

    let s0 = first.await.expect("first join").expect("first ok");
    for w in waiters {
        let s = w.await.expect("waiter join").expect("waiter ok");
        assert!(Arc::ptr_eq(&s0, &s));
    }
    assert_eq!(attempts.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn canceled_admin_commit_still_invalidates_cache() {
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
        let fut = admin::commit_and_invalidate(&state, tx);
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

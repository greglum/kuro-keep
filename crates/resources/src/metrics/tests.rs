use uuid::Uuid;

use super::{PgPool, escape_label, load_retained_metrics};

#[test]
fn escapes_prometheus_label_special_chars() {
    assert_eq!(escape_label("a\\b\"c\nd\re"), "a\\\\b\\\"c\\nd e");
}

#[tokio::test]
async fn retained_metrics_keep_top_series_and_sum_overflow() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    let name = format!("mw_metrics_{}", Uuid::new_v4().simple());
    let url = kernel::test_db::create_isolated_database(&base, &name).await;
    let db = PgPool::connect(&url).await.expect("connect to isolated database");
    kernel::MIGRATOR.run(&db).await.expect("migrations");
    sqlx::raw_sql(
        "INSERT INTO apps (id, display_name) VALUES ('test-app', 'Test app');
         INSERT INTO principals (id, issuer, subject)
         VALUES ('00000000-0000-0000-0000-000000000001', 'https://issuer.test', 'test-user');

         WITH series(resource_id, n, duration_ms, input_tokens, output_tokens, cost_micros) AS (
             VALUES ('alpha', 2, 5, 3, 2, 10), ('bravo', 2, 7, 9, 4, 10),
                    ('charlie', 3, 2, 1, 7, 20), ('delta', 1, NULL, 11, 3, NULL)
         ), requests AS (
             INSERT INTO resource_requests (id, app_id, principal_id, resource_id, operation, outcome, duration_ms)
             SELECT gen_random_uuid(), 'test-app', '00000000-0000-0000-0000-000000000001',
                    resource_id, 'model.generate', 'ok', duration_ms
               FROM series CROSS JOIN LATERAL generate_series(1, n)
             RETURNING id, app_id, principal_id, resource_id, operation
         )
         INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id, resource_revision,
                                      operation, period, state, est_tokens, input_tokens, output_tokens, cost_micros)
         SELECT r.id, r.app_id, r.principal_id, r.resource_id, 1, r.operation, CURRENT_DATE,
                'settled', 100, s.input_tokens, s.output_tokens, s.cost_micros
           FROM requests r JOIN series s USING (resource_id);

         INSERT INTO guardrail_policies (id, display_name, stage, action, rules)
         SELECT DISTINCT resource_id, resource_id, 'input', 'audit', '[]'::jsonb FROM resource_requests;
         INSERT INTO guardrail_hits (id, policy_id, request_id, app_id, principal_id, stage,
                                     rule_kind, action, match_count)
         SELECT gen_random_uuid(), resource_id, id, app_id, principal_id, 'input', 'literal', 'audit', 1
           FROM resource_requests",
    )
    .execute(&db)
    .await
    .expect("seed four series in each family");

    let other = "_other";
    let app = "test-app";
    let (mut reqs, mut paid, mut hits) = load_retained_metrics(&db, 2).await.expect("capped");
    // The database locale can sort the overflow label before or after real IDs.
    reqs.sort_unstable_by(|a, b| a.resource_id.cmp(&b.resource_id));
    paid.sort_unstable_by(|a, b| a.resource_id.cmp(&b.resource_id));
    hits.sort_unstable_by(|a, b| a.policy_id.cmp(&b.policy_id));
    assert_eq!(
        reqs.iter()
            .map(|r| (
                r.app_id.as_str(),
                r.resource_id.as_str(),
                r.operation.as_str(),
                r.outcome.as_str(),
                r.cnt,
                r.duration_ms_sum,
                r.duration_ms_count,
            ))
            .collect::<Vec<_>>(),
        [
            (other, other, other, other, 3, 14, 2),
            (app, "alpha", "model.generate", "ok", 2, 10, 2),
            (app, "charlie", "model.generate", "ok", 3, 6, 3),
        ]
    );
    assert_eq!(
        paid.iter()
            .map(|p| (
                p.app_id.as_str(),
                p.resource_id.as_str(),
                p.input_tokens,
                p.output_tokens,
                p.cost_micros,
            ))
            .collect::<Vec<_>>(),
        [
            (other, other, 29, 11, 20),
            (app, "alpha", 6, 4, 20),
            (app, "charlie", 3, 21, 60),
        ]
    );
    assert_eq!(
        hits.iter()
            .map(|h| (h.policy_id.as_str(), h.stage.as_str(), h.action.as_str(), h.cnt))
            .collect::<Vec<_>>(),
        [
            (other, other, other, 3),
            ("alpha", "input", "audit", 2),
            ("charlie", "input", "audit", 3),
        ]
    );

    let expected = ["alpha", "bravo", "charlie", "delta"];
    for limit in [4, 5] {
        let (reqs, paid, hits) = load_retained_metrics(&db, limit).await.expect("no overflow");
        assert_eq!(
            reqs.iter().map(|r| r.resource_id.as_str()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            paid.iter().map(|p| p.resource_id.as_str()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            hits.iter().map(|h| h.policy_id.as_str()).collect::<Vec<_>>(),
            expected
        );
    }
}

#[tokio::test]
async fn retained_snapshot_reuses_load_until_five_second_expiry() {
    use std::time::{Duration, Instant};

    let cache = super::SnapshotCache::default();
    let first = cache
        .get(|| async { Ok("first snapshot".into()) })
        .await
        .expect("first load");
    let cached = cache
        .get(|| async { Err(sqlx::Error::PoolClosed) })
        .await
        .expect("fresh cache does not poll the database future");
    assert_eq!(cached, first);

    {
        let mut state = cache.0.lock().expect("cache lock");
        state.cached.as_mut().expect("cached value").0 = Instant::now() - Duration::from_secs(5);
    }
    let refreshed = cache
        .get(|| async { Ok("new snapshot".into()) })
        .await
        .expect("refresh");
    assert_eq!(&*refreshed, "new snapshot");
}

#[tokio::test]
async fn concurrent_cold_scrapes_coalesce_to_one_load() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;

    let cache = Arc::new(super::SnapshotCache::default());
    let loads = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let leader = {
        let cache = Arc::clone(&cache);
        let loads = Arc::clone(&loads);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        tokio::spawn(async move {
            cache
                .get(|| {
                    let loads = Arc::clone(&loads);
                    let entered = Arc::clone(&entered);
                    let release = Arc::clone(&release);
                    async move {
                        loads.fetch_add(1, Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        Ok("shared snapshot".into())
                    }
                })
                .await
        })
    };

    entered.notified().await;
    let mut waiters = Vec::new();
    for _ in 0..4 {
        let cache = Arc::clone(&cache);
        let loads = Arc::clone(&loads);
        waiters.push(tokio::spawn(async move {
            cache
                .get(|| {
                    loads.fetch_add(1, Ordering::SeqCst);
                    async { Err(sqlx::Error::PoolClosed) }
                })
                .await
        }));
    }
    tokio::task::yield_now().await;
    release.notify_one();

    let first = leader.await.expect("leader join").expect("leader result");
    assert_eq!(&*first, "shared snapshot");
    for w in waiters {
        let got = w.await.expect("waiter join").expect("waiter result");
        assert_eq!(got, first);
    }
    assert_eq!(loads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dropped_leader_clears_inflight_so_waiter_recovers() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;

    let cache = Arc::new(super::SnapshotCache::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());

    let leader = {
        let cache = Arc::clone(&cache);
        let calls = Arc::clone(&calls);
        let entered = Arc::clone(&entered);
        tokio::spawn(async move {
            cache
                .get(|| {
                    let calls = Arc::clone(&calls);
                    let entered = Arc::clone(&entered);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        entered.notify_one();
                        std::future::pending::<Result<String, sqlx::Error>>().await
                    }
                })
                .await
        })
    };

    entered.notified().await;
    let waiter = {
        let cache = Arc::clone(&cache);
        let calls = Arc::clone(&calls);
        tokio::spawn(async move {
            cache
                .get(|| {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok("recovered snapshot".into())
                    }
                })
                .await
        })
    };

    // Wait briefly for the waiter task to subscribe before aborting the leader.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    leader.abort();
    let _ = leader.await;

    let recovered = waiter.await.expect("waiter join").expect("recovered result");
    assert_eq!(&*recovered, "recovered snapshot");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

use super::{Terminal, Transition, finish_and_record};
use crate::process_metrics::ProcessMetrics;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

#[tokio::test]
async fn finish_and_record_confirms_already_settled_and_rejects_mismatched_state() {
    let url = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    kernel::test_db::create_database(&url, false).await;
    let db = PgPoolOptions::new().connect(&url).await.expect("test database");
    kernel::MIGRATOR.run(&db).await.expect("migrations");

    let metrics = ProcessMetrics::new();
    let settle = Terminal::Settled {
        input: 7,
        output: 3,
        cost: Some(20),
    };
    for (first, confirmed_on_retry) in [(settle, true), (Terminal::NoCharge, false)] {
        let id = Uuid::now_v7();
        let app = id.simple().to_string();
        sqlx::query(
            "WITH req AS (
                INSERT INTO resource_requests (id, app_id, principal_id, resource_id, operation, outcome)
                VALUES ($1, $2, $1, 'test-model', 'model.embed', 'started')
                RETURNING id, app_id, principal_id, resource_id, operation
             )
             INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id,
                 resource_revision, operation, period, state, est_tokens)
             SELECT id, app_id, principal_id, resource_id, 1, operation, CURRENT_DATE, 'dispatched', 10
             FROM req",
        )
        .bind(id)
        .bind(app)
        .execute(&db)
        .await
        .expect("dispatched operation");
        assert!(finish_and_record(&db, &metrics, id, first).await.confirmed);
        let snapshot = metrics.snapshot();

        let finish = finish_and_record(&db, &metrics, id, settle).await;

        assert_eq!(finish.confirmed, confirmed_on_retry);
        assert_eq!(
            finish.transition,
            Some(Transition {
                changed: false,
                settled: None,
            })
        );
        assert_eq!(metrics.snapshot(), snapshot);
    }
}

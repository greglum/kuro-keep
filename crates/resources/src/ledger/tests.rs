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

#[tokio::test]
async fn mark_open_unresolved_raises_dispatched_rows_to_recovery_floor() {
    let base = std::env::var("MW_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:dev@127.0.0.1:55432/mw_resources_lib".into());
    let url = kernel::test_db::create_isolated_database(&base, "mw_resources_ledger_recovery").await;
    let db = PgPoolOptions::new()
        .connect(&url)
        .await
        .expect("isolated ledger database");
    kernel::MIGRATOR.run(&db).await.expect("migrations");
    sqlx::query("DELETE FROM paid_operations WHERE state IN ('reserved', 'dispatched')")
        .execute(&db)
        .await
        .expect("clear stale open rows");

    let insert_reserved = |id: Uuid, est_tokens: i64, est_cost: Option<i64>| {
        let db = db.clone();
        async move {
            let app = id.simple().to_string();
            sqlx::query(
                "WITH req AS (
                    INSERT INTO resource_requests (id, app_id, principal_id, resource_id, operation, outcome)
                    VALUES ($1, $2, $1, 'test-model', 'model.generate', 'started')
                    RETURNING id, app_id, principal_id, resource_id, operation
                 )
                 INSERT INTO paid_operations (request_id, app_id, principal_id, resource_id,
                     resource_revision, operation, period, state, est_tokens, est_cost_micros)
                 SELECT id, app_id, principal_id, resource_id, 1, operation, CURRENT_DATE, 'reserved', $3, $4
                 FROM req",
            )
            .bind(id)
            .bind(app)
            .bind(est_tokens)
            .bind(est_cost)
            .execute(&db)
            .await
            .expect("insert reserved");
        }
    };

    let raised = Uuid::now_v7();
    let unpriced = Uuid::now_v7();
    let monotonic = Uuid::now_v7();
    let flat_none = Uuid::now_v7();
    let still_reserved = Uuid::now_v7();

    insert_reserved(raised, 50, Some(60)).await;
    insert_reserved(unpriced, 50, None).await;
    insert_reserved(monotonic, 200, Some(300)).await;
    insert_reserved(flat_none, 0, Some(500)).await;
    insert_reserved(still_reserved, 50, Some(60)).await;

    assert_eq!(
        super::mark_dispatched(
            &db,
            raised,
            Some(super::Floor {
                tokens: 400,
                cost: Some(500)
            })
        )
        .await
        .expect("dispatch raised"),
        super::DispatchIntent::Marked
    );
    assert_eq!(
        super::mark_dispatched(
            &db,
            unpriced,
            Some(super::Floor {
                tokens: 400,
                cost: None
            })
        )
        .await
        .expect("dispatch unpriced"),
        super::DispatchIntent::Marked
    );
    assert_eq!(
        super::mark_dispatched(
            &db,
            monotonic,
            Some(super::Floor {
                tokens: 20,
                cost: Some(30)
            })
        )
        .await
        .expect("dispatch monotonic"),
        super::DispatchIntent::Marked
    );
    assert_eq!(
        super::mark_dispatched(&db, flat_none, None)
            .await
            .expect("dispatch flat_none"),
        super::DispatchIntent::Marked
    );

    // While still dispatched, the admission estimates remain untouched.
    let while_open: (i64, Option<i64>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT est_tokens, est_cost_micros, recovery_tokens, recovery_cost_micros
           FROM paid_operations WHERE request_id = $1",
    )
    .bind(raised)
    .fetch_one(&db)
    .await
    .expect("read dispatched");
    assert_eq!(while_open, (50, Some(60), Some(400), Some(500)));

    let count = super::mark_open_unresolved(&db, "process_restart", None, None)
        .await
        .expect("mark_open_unresolved");
    assert_eq!(count, Some(5));

    let read_est = |id: Uuid| {
        let db = db.clone();
        async move {
            sqlx::query_as::<_, (String, i64, Option<i64>)>(
                "SELECT state, est_tokens, est_cost_micros FROM paid_operations WHERE request_id = $1",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .expect("read est")
        }
    };
    assert_eq!(read_est(raised).await, ("unresolved".into(), 400, Some(500)));
    assert_eq!(read_est(unpriced).await, ("unresolved".into(), 400, None));
    assert_eq!(read_est(monotonic).await, ("unresolved".into(), 200, Some(300)));
    assert_eq!(read_est(flat_none).await, ("unresolved".into(), 0, Some(500)));
    assert_eq!(
        read_est(still_reserved).await,
        ("unresolved".into(), 50, Some(60))
    );
}

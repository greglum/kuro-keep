use std::time::{Duration, Instant};

use kernel::Kernel;

use crate::{accounting, ledger, state};

/// Bounded retention for this crate's tables, after releasing ownerless `reserved` holds with no
/// charge (`ledger::mark_stale_reserved`). Never deletes unresolved or open operations,
/// operations from the current budget period, or idempotency records inside their window.
/// Audit events are pruned by `access::prune`.
pub async fn prune(kernel: &Kernel) {
    let l = &kernel.config.limits;
    let batch = i64::from(l.retention_batch);
    // Every owner's deadline starts inside its request and ends within the model timeout.
    let ownerless = l
        .request_timeout_secs
        .saturating_add(l.model_timeout_secs)
        .saturating_add(60);
    match ledger::mark_stale_reserved(&kernel.db, ownerless as f64, batch).await {
        Ok(ids) if ids.is_empty() => {}
        // Request ids only, at most `retention_batch` of them, so an operator can trace each one.
        Ok(ids) => tracing::warn!(
            count = ids.len(),
            request_ids = ?ids,
            "reserved paid operations with no owner released with no charge"
        ),
        Err(e) => tracing::warn!(kind = %state::db_kind(&e), "could not mark ownerless reservations"),
    }
    let days = i32::try_from(l.retention_days).unwrap_or(i32::MAX);
    let period = accounting::period_of(time::OffsetDateTime::now_utc());
    // Idempotency rows outlive their window by the future skew, the request timeout and 5 s. A
    // key's age is checked before `accounting::reserve` waits for the budget lock and inserts the
    // binding. Every reservation, failover included, runs inside its request, so a retry admitted
    // just before expiry still finds the original. Both the app clock, which admits keys, and the
    // database clock must pass the cutoff, so neither running ahead prunes a key early. Not
    // `ownerless`, which times an already committed hold. `embedded` ingest jobs with no key also
    // wait this long since their last update; `pending` ones wait `ownerless`, because the owner
    // that created one may still be in its provider call and need the stored text.
    let app_now = time::OffsetDateTime::now_utc();
    let margin = l
        .idempotency_future_skew_secs
        .saturating_add(l.request_timeout_secs)
        .saturating_add(5) as f64;
    // Every statement binds the same parameters through `p`; each uses what it needs.
    let params = "WITH p AS (SELECT $1::bigint AS batch, $2::int AS days, $3::date AS period,
            $4::float8 AS margin, $5::timestamptz AS app_now, $6::float8 AS ownerless) ";
    // `ctid = ANY(ARRAY(...))` runs the bounded select once and deletes only its rows (a TID
    // scan); `key IN (subquery)` planned a hash join over a scan of the whole table per batch.
    let statements: [(&str, &str); 10] = [
        (
            "idempotency_keys",
            "DELETE FROM idempotency_keys WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM idempotency_keys, p
                 WHERE expires_at < LEAST(now(), p.app_now) - make_interval(secs => p.margin)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "corpus_ingest_jobs_pending",
            "UPDATE corpus_ingest_jobs
                SET state = 'failed', pending_chunks = NULL, pending_vectors = NULL,
                    error_code = 'expired', error_message = 'Idempotency window expired before vector commit.',
                    updated_at = now()
              WHERE ctid = ANY(ARRAY(
               SELECT j.ctid FROM corpus_ingest_jobs j, p
                 WHERE j.state = 'embedded'
                   AND j.updated_at < now() - make_interval(secs => p.margin)
                   AND NOT EXISTS (SELECT 1 FROM idempotency_keys k WHERE k.request_id = j.request_id)
                 LIMIT (SELECT batch FROM p)))",
        ),
        // A `pending` job whose billing is closed (a restart left it `unresolved`, its hold was
        // released, or an operator reconciled it) never resumes. `dispatched` work may still be
        // running, whatever its age, and so may `reserved` work until the release above. A hold
        // that release closed can be cleared in this same sweep: it can no longer dispatch, so
        // its owner never needs the text. The row lock re-reads the job, so a settlement that just
        // stored its vectors is not undone; one still to come finds the job `failed`, stores
        // nothing and answers with the recorded error (`ingest::settle`).
        (
            "corpus_ingest_jobs_interrupted",
            "UPDATE corpus_ingest_jobs
                SET state = 'failed', pending_chunks = NULL, pending_vectors = NULL,
                    error_code = 'expired',
                    error_message = 'Idempotency window expired before embedding finished; check Operations ledger before uploading again.',
                    updated_at = now()
              WHERE ctid = ANY(ARRAY(
               SELECT j.ctid FROM corpus_ingest_jobs j
                 JOIN paid_operations o ON o.request_id = j.request_id, p
                 WHERE j.state = 'pending'
                   AND o.state NOT IN ('reserved', 'dispatched')
                   AND j.updated_at < now() - make_interval(secs => p.ownerless)
                   AND NOT EXISTS (SELECT 1 FROM idempotency_keys k WHERE k.request_id = j.request_id)
                 LIMIT (SELECT batch FROM p)
                   FOR UPDATE OF j SKIP LOCKED))",
        ),
        (
            "paid_operations",
            "DELETE FROM paid_operations WHERE ctid = ANY(ARRAY(
               SELECT o.ctid FROM paid_operations o, p
                 WHERE o.state IN ('settled', 'released_no_charge') AND o.period < p.period
                   AND COALESCE(o.finished_at, o.reserved_at) < now() - make_interval(days => p.days)
                   AND NOT EXISTS (SELECT 1 FROM idempotency_keys k WHERE k.request_id = o.request_id)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "resource_requests",
            "DELETE FROM resource_requests WHERE ctid = ANY(ARRAY(
               SELECT q.ctid FROM resource_requests q, p
                 WHERE q.started_at < now() - make_interval(days => p.days)
                   AND NOT EXISTS (SELECT 1 FROM paid_operations o WHERE o.request_id = q.id)
                   AND NOT EXISTS (SELECT 1 FROM idempotency_keys k WHERE k.request_id = q.id)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "guardrail_hits",
            "DELETE FROM guardrail_hits WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM guardrail_hits, p
                 WHERE created_at < now() - make_interval(days => p.days)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "guardrail_locks",
            "DELETE FROM guardrail_locks WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM guardrail_locks, p
                 WHERE COALESCE(cleared_at, locked_until) < now() - make_interval(days => p.days)
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "threads",
            "DELETE FROM threads WHERE ctid = ANY(ARRAY(
               SELECT ctid FROM threads, p
                 WHERE updated_at < now() - make_interval(days => p.days)
                   AND (active_turn_id IS NULL OR active_turn_expires_at < now())
                 LIMIT (SELECT batch FROM p)))",
        ),
        (
            "responses_detach",
            "UPDATE responses SET previous_response_id = NULL WHERE ctid = ANY(ARRAY(
               SELECT c.ctid FROM responses c
                 JOIN responses parent
                   ON parent.app_id = c.app_id
                  AND parent.principal_id = c.principal_id
                  AND parent.id = c.previous_response_id, p
                WHERE parent.created_at < now() - make_interval(days => p.days)
                ORDER BY c.id
                LIMIT (SELECT batch FROM p)
                  FOR UPDATE OF c SKIP LOCKED))",
        ),
        (
            "responses",
            "DELETE FROM responses WHERE ctid = ANY(ARRAY(
               SELECT r.ctid FROM responses r, p
                 WHERE r.created_at < now() - make_interval(days => p.days)
                   AND NOT EXISTS (
                       SELECT 1 FROM responses c
                        WHERE c.app_id = r.app_id
                          AND c.principal_id = r.principal_id
                          AND c.previous_response_id = r.id
                   )
                 ORDER BY r.id
                 LIMIT (SELECT batch FROM p)
                   FOR UPDATE SKIP LOCKED))",
        ),
    ];
    // Batches repeat until one comes back short, so the backlog drains however fast rows arrive;
    // each table stops after this long so one hourly run has a finite cost.
    const PRUNE_BUDGET: Duration = Duration::from_secs(120);
    for (table, sql) in statements {
        let sql = format!("{params}{sql}");
        let mut total = 0u64;
        let deadline = Instant::now() + PRUNE_BUDGET;
        loop {
            let q = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(batch)
                .bind(days)
                .bind(period)
                .bind(margin)
                .bind(app_now)
                .bind(ownerless as f64);
            let r = q.execute(&kernel.db).await;
            match r {
                Ok(done) => {
                    total += done.rows_affected();
                    if done.rows_affected() < batch as u64 {
                        break;
                    }
                    if Instant::now() >= deadline {
                        tracing::warn!(
                            table,
                            "retention prune hit its time budget; the rest waits for the next run"
                        );
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(kind = %state::db_kind(&e), table, "retention prune failed");
                    break;
                }
            }
        }
        if total > 0 {
            tracing::info!(table, rows = total, "retention pruned");
        }
    }
}

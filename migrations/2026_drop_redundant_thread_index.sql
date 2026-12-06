-- UNIQUE (thread_id, seq) on thread_messages already has a btree index with the same columns,
-- order and operator classes, so this second index only adds write and storage cost.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';

-- Migrations run in a transaction, where DROP INDEX CONCURRENTLY is not allowed. The plain drop
-- takes ACCESS EXCLUSIVE on thread_messages until commit; it only removes the index, and
-- lock_timeout bounds the wait for that lock.
-- squawk-ignore require-concurrent-index-deletion
DROP INDEX IF EXISTS thread_messages_thread_seq_idx;

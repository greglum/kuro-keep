-- The operator operations list pages one state newest first (`admin_ledger::operations`, by
-- default `unresolved`). Without this index a page walks the primary key past every row in other
-- states; with it the page reads only rows in the requested state.
CREATE INDEX paid_operations_state ON paid_operations (state, request_id);

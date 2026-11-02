-- The operator audit list (`admin_audit::list`) pages newest first by id under one filter at a
-- time; each filter gets an index ending in id, so a page is a short backward index scan.
-- `target_kind` and `target_id` filter through `audit_events_target`.
CREATE INDEX audit_events_action ON audit_events (action, id);
CREATE INDEX audit_events_actor ON audit_events (actor_principal, id);
CREATE INDEX audit_events_outcome ON audit_events (outcome, id);

-- `/api/v1/me` lists a principal's publisher apps; the primary key leads with app_id.
CREATE INDEX app_publishers_principal ON app_publishers (principal_id, app_id);

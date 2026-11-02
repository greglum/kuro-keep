-- The operator grant list pages each grant table by grant time, then its primary key
-- (`access::admin_grants::list`). These indexes hold that order, so a page reads its rows from
-- the index instead of sorting the whole table.
CREATE INDEX user_app_access_granted ON user_app_access (granted_at, principal_id, app_id);
CREATE INDEX app_publishers_granted ON app_publishers (granted_at, app_id, principal_id);
CREATE INDEX app_resource_grants_granted ON app_resource_grants (granted_at, app_id, resource_id, operation);
CREATE INDEX user_resource_grants_granted ON user_resource_grants (granted_at, principal_id, resource_id, operation);

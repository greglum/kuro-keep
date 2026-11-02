-- The operator corpus-grant list (`admin_corpus::list`) pages every grant, or one resource's, in
-- (resource, corpus, grantee) order. The primary keys lead with the app or principal, so each
-- grant table gets an index in the list's order.
CREATE INDEX app_corpus_grants_resource ON app_corpus_grants (resource_id, corpus, app_id);
CREATE INDEX user_corpus_grants_resource ON user_corpus_grants (resource_id, corpus, principal_id);
CREATE INDEX document_grants_resource ON document_grants (resource_id, corpus, principal_id, document_id);

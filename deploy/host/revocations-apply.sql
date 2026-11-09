-- Run on the restored copy as mw_control by recovery.sh, after the INSERTs revocations-read.sql
-- printed from the live database. Removes each grant the live database no longer has and turns off
-- each operator flag, app, resource and connection the live database has off, makes protected each
-- app the live database protects, and takes private-network access from each connection the live
-- database denies it, so a restore never brings back access revoked after its snapshot. Nothing the live database added is copied: a
-- restore keeps the backup's grants otherwise. Prints the counts it changed.
WITH
  a AS (DELETE FROM user_app_access x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
          WHERE t = 'user_app_access' AND k = jsonb_build_object('p', x.principal_id, 'a', x.app_id)::text) RETURNING 1),
  b AS (DELETE FROM app_publishers x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
          WHERE t = 'app_publishers' AND k = jsonb_build_object('p', x.principal_id, 'a', x.app_id)::text) RETURNING 1),
  c AS (DELETE FROM app_resource_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
          WHERE t = 'app_resource_grants'
            AND k = jsonb_build_object('a', x.app_id, 'r', x.resource_id, 'o', x.operation)::text) RETURNING 1),
  d AS (DELETE FROM user_resource_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
          WHERE t = 'user_resource_grants'
            AND k = jsonb_build_object('p', x.principal_id, 'r', x.resource_id, 'o', x.operation)::text) RETURNING 1),
  e AS (DELETE FROM app_corpus_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
          WHERE t = 'app_corpus_grants'
            AND k = jsonb_build_object('a', x.app_id, 'r', x.resource_id, 'c', x.corpus)::text) RETURNING 1),
  f AS (DELETE FROM user_corpus_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
          WHERE t = 'user_corpus_grants'
            AND k = jsonb_build_object('p', x.principal_id, 'r', x.resource_id, 'c', x.corpus)::text) RETURNING 1),
  g AS (DELETE FROM document_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
          WHERE t = 'document_grants'
            AND k = jsonb_build_object('p', x.principal_id, 'r', x.resource_id, 'c', x.corpus, 'd', x.document_id)::text)
        RETURNING 1),
  op AS (UPDATE principals SET is_operator = false WHERE is_operator
           AND id::text IN (SELECT k FROM pg_temp.live WHERE t = 'principals.off') RETURNING 1),
  rs AS (UPDATE resources SET enabled = false WHERE enabled
           AND id IN (SELECT k FROM pg_temp.live WHERE t = 'resources.off') RETURNING 1),
  -- One UPDATE per table: PostgreSQL applies only one change to a row two CTEs both update. The
  -- counts read the statement's starting snapshot, before any change.
  ap AS (UPDATE apps SET
           enabled = enabled AND id NOT IN (SELECT k FROM pg_temp.live WHERE t = 'apps.off'),
           asset_visibility = CASE WHEN id IN (SELECT k FROM pg_temp.live WHERE t = 'apps.protected')
                                   THEN 'protected' ELSE asset_visibility END
         WHERE id IN (SELECT k FROM pg_temp.live WHERE t IN ('apps.off', 'apps.protected'))),
  cn AS (UPDATE connections SET
           enabled = enabled AND id NOT IN (SELECT k FROM pg_temp.live WHERE t = 'connections.off'),
           allow_private_network = allow_private_network
             AND id NOT IN (SELECT k FROM pg_temp.live WHERE t = 'connections.public_only')
         WHERE id IN (SELECT k FROM pg_temp.live WHERE t IN ('connections.off', 'connections.public_only'))),
  ap_off AS (SELECT count(*) AS n FROM apps WHERE enabled
               AND id IN (SELECT k FROM pg_temp.live WHERE t = 'apps.off')),
  ap_pv AS (SELECT count(*) AS n FROM apps WHERE asset_visibility <> 'protected'
              AND id IN (SELECT k FROM pg_temp.live WHERE t = 'apps.protected')),
  cn_off AS (SELECT count(*) AS n FROM connections WHERE enabled
               AND id IN (SELECT k FROM pg_temp.live WHERE t = 'connections.off')),
  cn_pn AS (SELECT count(*) AS n FROM connections WHERE allow_private_network
              AND id IN (SELECT k FROM pg_temp.live WHERE t = 'connections.public_only'))
SELECT format('revocations applied: %s grant(s) removed, %s operator(s) demoted, %s app(s), %s resource(s) and %s connection(s) turned off, %s app(s) protected, %s connection(s) kept off private networks',
  (SELECT count(*) FROM a) + (SELECT count(*) FROM b) + (SELECT count(*) FROM c) + (SELECT count(*) FROM d)
    + (SELECT count(*) FROM e) + (SELECT count(*) FROM f) + (SELECT count(*) FROM g),
  (SELECT count(*) FROM op), (SELECT n FROM ap_off), (SELECT count(*) FROM rs), (SELECT n FROM cn_off),
  (SELECT n FROM ap_pv), (SELECT n FROM cn_pn));

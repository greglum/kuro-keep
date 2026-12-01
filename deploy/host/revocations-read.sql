-- Run on the live control database as mw_control by recovery.sh. Prints one INSERT per grant that
-- still exists, per API key still unrevoked, and per principal, app, resource or connection that is
-- now off or tightened, for revocations-apply.sql to compare a restored copy against. Keys are
-- listed by what is still active, not by what was revoked, so a key revoked, deleted or missing on
-- live is revoked in the copy. Every app's conversation storage flag and generation are listed too,
-- read through to_jsonb so a live database left at migration 2018 or 2019 by a failed upgrade can
-- be read: it lists none, and the copy then stores no conversations. Each active guardrail lock is
-- listed in full, for the copy to take over. The group, API key and guardrail lock tables must exist
-- (2018_groups, 0004_api_keys, 2014_guardrails). Read only.
SELECT format('INSERT INTO pg_temp.live VALUES (%L, %L);', t, k) FROM (
  SELECT 'user_app_access' AS t, jsonb_build_object('p', principal_id, 'a', app_id)::text AS k
    FROM user_app_access
  UNION ALL SELECT 'app_publishers', jsonb_build_object('p', principal_id, 'a', app_id)::text
    FROM app_publishers
  UNION ALL SELECT 'app_resource_grants', jsonb_build_object('a', app_id, 'r', resource_id, 'o', operation)::text
    FROM app_resource_grants
  UNION ALL SELECT 'user_resource_grants', jsonb_build_object('p', principal_id, 'r', resource_id, 'o', operation)::text
    FROM user_resource_grants
  UNION ALL SELECT 'app_corpus_grants', jsonb_build_object('a', app_id, 'r', resource_id, 'c', corpus)::text
    FROM app_corpus_grants
  UNION ALL SELECT 'user_corpus_grants', jsonb_build_object('p', principal_id, 'r', resource_id, 'c', corpus)::text
    FROM user_corpus_grants
  UNION ALL SELECT 'document_grants',
         jsonb_build_object('p', principal_id, 'r', resource_id, 'c', corpus, 'd', document_id)::text
    FROM document_grants
  UNION ALL SELECT 'groups', id FROM groups
  UNION ALL SELECT 'group_members',
         jsonb_build_object('g', group_id, 'p', principal_id, 's', source)::text
    FROM group_members
  UNION ALL SELECT 'group_app_access',
         jsonb_build_object('g', group_id, 'a', app_id)::text
    FROM group_app_access
  UNION ALL SELECT 'group_resource_grants',
         jsonb_build_object('g', group_id, 'r', resource_id, 'o', operation)::text
    FROM group_resource_grants
  UNION ALL SELECT 'group_corpus_grants',
         jsonb_build_object('g', group_id, 'r', resource_id, 'c', corpus)::text
    FROM group_corpus_grants
  -- A key expired on live is left out, so the copy revokes it even if its snapshot row had a later expiry.
  UNION ALL SELECT 'api_keys.active', id::text FROM api_keys
    WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())
  UNION ALL SELECT 'principals.off', id::text FROM principals WHERE NOT is_operator
  UNION ALL SELECT 'apps.off', id FROM apps WHERE NOT enabled
  UNION ALL SELECT 'resources.off', id FROM resources WHERE NOT enabled
  UNION ALL SELECT 'connections.off', id FROM connections WHERE NOT enabled
  UNION ALL SELECT 'apps.protected', id FROM apps WHERE asset_visibility = 'protected'
  UNION ALL SELECT 'connections.public_only', id FROM connections WHERE NOT allow_private_network
  UNION ALL SELECT 'apps.threads',
         jsonb_build_object('a', j -> 'id', 's', j -> 'store_threads', 'g', j -> 'threads_generation')::text
    FROM (SELECT to_jsonb(apps) AS j FROM apps) a WHERE j ? 'threads_generation'
  -- Active as the server judges it (check_lock in crates/resources/src/guardrails/hits.rs).
  UNION ALL SELECT 'guardrail_locks.active',
         jsonb_build_object('id', id, 'o', policy_id, 'a', app_id, 'p', principal_id, 'why', reason,
                            'u', locked_until, 'n', created_at)::text
    FROM guardrail_locks WHERE cleared_at IS NULL AND locked_until > now()
) s;

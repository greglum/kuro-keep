-- Run on the live control database as mw_control by recovery.sh. Prints one INSERT per grant that
-- still exists, per API key still unrevoked, and per principal, app, resource or connection that is
-- now off, disabled or tightened, for revocations-apply.sql to compare a restored copy against. Keys are
-- listed by what is still active, not by what was revoked, so a key revoked, deleted or missing on
-- live is revoked in the copy. Every app's conversation storage flag and generation are listed too,
-- read through to_jsonb so a live database left at migration 2018 or 2019 by a failed upgrade can
-- be read: it lists none, and the copy then stores no conversations. Each active guardrail lock is
-- listed in full, for the copy to take over. Upstream MCP servers still enabled or allowed private
-- networks, tools still approved for their current hash, and per-tool grants are listed by what is
-- still active, so anything turned off or removed on live is off in the copy too. Endpoint hashes
-- let the copy reject a retired endpoint without copying its URL. Those tables are
-- read through query_to_xml only where to_regclass finds them, so a live database left before
-- 2023_mcp_upstreams or 2024_mcp_upstream_tools by a failed upgrade can be read: it lists none of
-- their rows (hex inside the XML, so no text is changed), and the copy keeps none of them on. The
-- group, API key and guardrail lock tables must exist (2018_groups, 0004_api_keys,
-- 2014_guardrails). Read only, and one statement.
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
  UNION ALL SELECT 'principals.off', jsonb_build_object('p', id, 'i', issuer, 's', subject)::text
    FROM principals WHERE NOT is_operator
  -- Read through to_jsonb so a live database from before 1002_principal_disabled lists none. The
  -- sign-in identity goes with each, since the copy may hold it under another id or not at all.
  UNION ALL SELECT 'principals.disabled', jsonb_build_object('p', j -> 'id', 'i', j -> 'issuer',
                                                             's', j -> 'subject', 'd', j -> 'disabled_at')::text
    FROM (SELECT to_jsonb(principals) AS j FROM principals) p WHERE j ->> 'disabled_at' IS NOT NULL
  UNION ALL SELECT 'apps.off', id FROM apps WHERE NOT enabled
  UNION ALL SELECT 'resources.off', id FROM resources WHERE NOT enabled
  UNION ALL SELECT 'connections.off', id FROM connections WHERE NOT enabled
  UNION ALL SELECT 'apps.protected', id FROM apps WHERE asset_visibility = 'protected'
  UNION ALL SELECT 'connections.public_only', id FROM connections WHERE NOT allow_private_network
  UNION ALL SELECT 'apps.threads',
         jsonb_build_object('a', j -> 'id', 's', j -> 'store_threads', 'g', j -> 'threads_generation')::text
    FROM (SELECT to_jsonb(apps) AS j FROM apps) a WHERE j ? 'threads_generation'
  UNION ALL SELECT convert_from(decode((xpath('/row/t/text()', r))[1]::text, 'hex'), 'UTF8'),
                   convert_from(decode((xpath('/row/k/text()', r))[1]::text, 'hex'), 'UTF8')
    FROM (VALUES
      ('mcp_upstreams', $q$
        SELECT 'mcp_upstreams.on' AS t, id AS k FROM mcp_upstreams WHERE enabled
        UNION ALL SELECT 'mcp_upstreams.private', id FROM mcp_upstreams WHERE allow_private_network
        UNION ALL SELECT 'mcp_upstreams.endpoint',
               jsonb_build_object('u', id, 'e', encode(sha256(convert_to(endpoint_url, 'UTF8')), 'hex'))::text
          FROM mcp_upstreams
      $q$),
      ('mcp_upstream_tools', $q$
        SELECT 'mcp_upstream_tools.approved' AS t,
               jsonb_build_object('u', upstream_id, 't', tool_name, 'h', approved_sha256)::text AS k
          FROM mcp_upstream_tools WHERE approved AND NOT removed_upstream AND approved_sha256 = definition_sha256
        UNION ALL SELECT 'app_mcp_tool_grants', jsonb_build_object('a', app_id, 'u', upstream_id, 't', tool_name)::text
          FROM app_mcp_tool_grants
        UNION ALL SELECT 'user_mcp_tool_grants', jsonb_build_object('p', principal_id, 'u', upstream_id, 't', tool_name)::text
          FROM user_mcp_tool_grants
        UNION ALL SELECT 'group_mcp_tool_grants', jsonb_build_object('g', group_id, 'u', upstream_id, 't', tool_name)::text
          FROM group_mcp_tool_grants
      $q$)
    ) AS q (needs, body),
    unnest(xpath('/table/row', query_to_xml(
      CASE WHEN to_regclass(q.needs) IS NULL THEN 'SELECT 1 WHERE false'
           ELSE 'SELECT encode(convert_to(t, ''UTF8''), ''hex'') AS t, encode(convert_to(k, ''UTF8''), ''hex'') AS k
                   FROM (' || q.body || ') m' END,
      false, false, ''))) AS r
  -- Active as the server judges it (check_lock_and_generation in crates/resources/src/guardrails/hits.rs).
  UNION ALL SELECT 'guardrail_locks.active',
         jsonb_build_object('id', l.id, 'o', l.policy_id, 'a', l.app_id, 'p', l.principal_id,
                            'i', pr.issuer, 's', pr.subject, 'why', l.reason,
                            'u', l.locked_until, 'n', l.created_at)::text
    FROM guardrail_locks l JOIN principals pr ON pr.id = l.principal_id
    WHERE l.cleared_at IS NULL AND l.locked_until > now()
) s;

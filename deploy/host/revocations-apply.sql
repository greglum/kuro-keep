-- Run on the restored copy as mw_control by recovery.sh, after the INSERTs revocations-read.sql
-- printed from the live database. Removes each grant, group, and group membership the live database
-- no longer has (matching membership `source` so a restored manual row never outlives a live OIDC
-- membership) and turns off each operator flag, app, resource and connection the live database has
-- off, makes protected each app the live database protects, and takes private-network access from
-- each connection the live database denies it, so a restore never brings back access revoked after
-- its snapshot. It also revokes each API key the live database does not list as unrevoked, and
-- disables each sign-in identity (issuer, subject) the live database has disabled, at the live
-- time, adding a disabled principal with no roles for one the copy lacks. Disable wins, as for an
-- operator flag or app turned off in the copy. A copy from before 1002_principal_disabled cannot
-- hold a disable: this then raises and changes nothing. It warns when no enabled operator is left.
-- An app keeps storing conversations only if it does so on live too, and takes the greater conversation
-- generation of the two, so an opt-out stays in force and stored responses from before an off/on
-- cycle stay fenced. An app missing on live stops storing and, if it was storing, moves to a new
-- generation, as an opt-out would. Each guardrail lock active on live whose app and principal are
-- in the copy is active there too, to the later of the two expiries when the copy holds one for the
-- same policy, app and principal. If the copy cannot hold it (a backup from before 2014_guardrails
-- or from before the lock's policy), this raises an error and changes nothing. Unlocks are not
-- carried over. Nothing else the live database added is copied: a restore keeps the backup's
-- grants otherwise. An upstream MCP server the live database has disabled, denied private networks
-- or deleted is the same in the copy. A retired endpoint loses enabled and private-network access.
-- A tool approval needs the same endpoint and definition hash on live. Per-tool grants live no
-- longer has are removed. Group, API key, conversation
-- storage and upstream MCP reconciliation run only when the restored copy has those tables or
-- columns (migrations 2018_groups, 0004_api_keys, 2020_threads, 2023_mcp_upstreams and
-- 2024_mcp_upstream_tools), while legacy revocation checks always run. Prints the counts it changed.
CREATE OR REPLACE FUNCTION pg_temp.apply_revocations() RETURNS text LANGUAGE plpgsql AS $revocations$
DECLARE
  legacy_grants bigint := 0;
  grp_grants bigint := 0;
  grp_rows bigint := 0;
  demoted_ops bigint := 0;
  disabled_principals bigint := 0;
  disables_unheld text;
  has_disabled boolean := EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'principals'::regclass
                                    AND attname = 'disabled_at' AND NOT attisdropped);
  no_operator boolean;
  apps_off bigint := 0;
  res_off bigint := 0;
  conns_off bigint := 0;
  apps_prot bigint := 0;
  conns_pub bigint := 0;
  keys_revoked bigint := 0;
  apps_threads bigint := 0;
  mcp_grants bigint := 0;
  mcp_upstreams_off bigint := 0;
  mcp_tools_off bigint := 0;
  has_locks boolean := to_regclass('guardrail_locks') IS NOT NULL;
  -- Locks active on live, still unexpired, whose app and principal are in the copy: one per
  -- (policy, app, principal), the key the server allows one active lock for.
  live_locks jsonb;
  locks_unheld text;
  locks_extended bigint := 0;
  locks_added bigint := 0;
BEGIN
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
  SELECT
    (SELECT count(*) FROM a) + (SELECT count(*) FROM b) + (SELECT count(*) FROM c)
      + (SELECT count(*) FROM d) + (SELECT count(*) FROM e) + (SELECT count(*) FROM f)
      + (SELECT count(*) FROM g),
    (SELECT count(*) FROM op),
    (SELECT n FROM ap_off),
    (SELECT count(*) FROM rs),
    (SELECT n FROM cn_off),
    (SELECT n FROM ap_pv),
    (SELECT n FROM cn_pn)
  INTO legacy_grants, demoted_ops, apps_off, res_off, conns_off, apps_prot, conns_pub;

  -- A separate statement from the principals UPDATE above, which may have changed these rows.
  -- Sign-in finds a principal by its unique (issuer, subject), so that is the match. An identity
  -- the copy lacks is added disabled, so a sign-in after promotion cannot create it enabled.
  IF has_disabled THEN
    EXECUTE $disable$
      WITH lv AS (SELECT k::jsonb AS j FROM pg_temp.live WHERE t = 'principals.disabled'),
        up AS (UPDATE principals x SET disabled_at = (lv.j ->> 'd')::timestamptz FROM lv
                WHERE x.issuer = lv.j ->> 'i' AND x.subject = lv.j ->> 's' AND x.disabled_at IS NULL
               RETURNING 1),
        ad AS (INSERT INTO principals (id, issuer, subject, disabled_at)
               SELECT gen_random_uuid(), j ->> 'i', j ->> 's', (j ->> 'd')::timestamptz FROM lv
                WHERE NOT EXISTS (SELECT 1 FROM principals x WHERE x.issuer = j ->> 'i' AND x.subject = j ->> 's')
               ON CONFLICT DO NOTHING RETURNING 1)
      SELECT (SELECT count(*) FROM up) + (SELECT count(*) FROM ad)
    $disable$
    INTO disabled_principals;
  ELSE
    -- Every live disable counts, held or not: a later sign-in would recreate a missing one enabled.
    SELECT string_agg(k::jsonb ->> 'p', ', ') INTO disables_unheld
      FROM pg_temp.live WHERE t = 'principals.disabled';
    IF disables_unheld IS NOT NULL THEN
      RAISE EXCEPTION 'the restored copy cannot hold principal(s) disabled on the live database, because the backup is older than principal disables (migration 1002): %',
        disables_unheld
        USING HINT = 'Restore a newer set, or enable these principals on the live database first and disable them again after promoting (docs/RECOVERY.md, "Disabled principals").';
    END IF;
  END IF;
  EXECUTE format('SELECT NOT EXISTS (SELECT 1 FROM principals WHERE is_operator%s)',
                 CASE WHEN has_disabled THEN ' AND disabled_at IS NULL' ELSE '' END)
    INTO no_operator;

  IF to_regclass('groups') IS NOT NULL THEN
    EXECUTE $grp$
      WITH
        gm AS (DELETE FROM group_members x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'group_members'
                  AND k = jsonb_build_object('g', x.group_id, 'p', x.principal_id, 's', x.source)::text)
               RETURNING 1),
        ga AS (DELETE FROM group_app_access x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'group_app_access'
                  AND k = jsonb_build_object('g', x.group_id, 'a', x.app_id)::text)
               RETURNING 1),
        gr AS (DELETE FROM group_resource_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'group_resource_grants'
                  AND k = jsonb_build_object('g', x.group_id, 'r', x.resource_id, 'o', x.operation)::text)
               RETURNING 1),
        gc AS (DELETE FROM group_corpus_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'group_corpus_grants'
                  AND k = jsonb_build_object('g', x.group_id, 'r', x.resource_id, 'c', x.corpus)::text)
               RETURNING 1),
        gp AS (DELETE FROM groups x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'groups' AND k = x.id)
               RETURNING 1)
      SELECT
        (SELECT count(*) FROM gm) + (SELECT count(*) FROM ga)
          + (SELECT count(*) FROM gr) + (SELECT count(*) FROM gc),
        (SELECT count(*) FROM gp)
    $grp$
    INTO grp_grants, grp_rows;
  END IF;

  IF to_regclass('api_keys') IS NOT NULL THEN
    EXECUTE $keys$
      WITH rk AS (UPDATE api_keys x SET revoked_at = now()
                   WHERE revoked_at IS NULL AND NOT EXISTS (SELECT 1 FROM pg_temp.live
                     WHERE t = 'api_keys.active' AND k = x.id::text)
                  RETURNING 1)
      SELECT count(*) FROM rk
    $keys$
    INTO keys_revoked;
  END IF;

  IF to_regclass('mcp_upstreams') IS NOT NULL THEN
    EXECUTE $mcpu$
      WITH matching AS (
        SELECT x.id FROM mcp_upstreams x
          JOIN pg_temp.live l ON l.t = 'mcp_upstreams.endpoint'
            AND l.k = jsonb_build_object('u', x.id,
                        'e', encode(sha256(convert_to(x.endpoint_url, 'UTF8')), 'hex'))::text
      ), next AS (
        SELECT x.id,
               x.enabled AND m.id IS NOT NULL
                 AND x.id IN (SELECT k FROM pg_temp.live WHERE t = 'mcp_upstreams.on') AS enabled,
               x.allow_private_network AND m.id IS NOT NULL
                 AND x.id IN (SELECT k FROM pg_temp.live WHERE t = 'mcp_upstreams.private') AS private
          FROM mcp_upstreams x LEFT JOIN matching m ON m.id = x.id
      ), up AS (
        UPDATE mcp_upstreams x SET enabled = n.enabled, allow_private_network = n.private
          FROM next n WHERE x.id = n.id
            AND (x.enabled, x.allow_private_network) IS DISTINCT FROM (n.enabled, n.private)
          RETURNING 1
      )
      SELECT count(*) FROM up
    $mcpu$
    INTO mcp_upstreams_off;
  END IF;

  IF to_regclass('mcp_upstream_tools') IS NOT NULL THEN
    EXECUTE $mcpt$
      WITH
        tu AS (UPDATE mcp_upstream_tools x SET approved = false
                FROM mcp_upstreams u
                WHERE x.upstream_id = u.id AND x.approved AND NOT EXISTS (
                  SELECT 1 FROM pg_temp.live a, pg_temp.live e
                    WHERE a.t = 'mcp_upstream_tools.approved'
                      AND a.k = jsonb_build_object('u', x.upstream_id, 't', x.tool_name, 'h', x.approved_sha256)::text
                      AND e.t = 'mcp_upstreams.endpoint'
                      AND e.k = jsonb_build_object('u', u.id,
                                  'e', encode(sha256(convert_to(u.endpoint_url, 'UTF8')), 'hex'))::text)
               RETURNING 1),
        ag AS (DELETE FROM app_mcp_tool_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'app_mcp_tool_grants'
                  AND k = jsonb_build_object('a', x.app_id, 'u', x.upstream_id, 't', x.tool_name)::text)
               RETURNING 1),
        ug AS (DELETE FROM user_mcp_tool_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'user_mcp_tool_grants'
                  AND k = jsonb_build_object('p', x.principal_id, 'u', x.upstream_id, 't', x.tool_name)::text)
               RETURNING 1),
        gg AS (DELETE FROM group_mcp_tool_grants x WHERE NOT EXISTS (SELECT 1 FROM pg_temp.live
                WHERE t = 'group_mcp_tool_grants'
                  AND k = jsonb_build_object('g', x.group_id, 'u', x.upstream_id, 't', x.tool_name)::text)
               RETURNING 1)
      SELECT (SELECT count(*) FROM tu),
             (SELECT count(*) FROM ag) + (SELECT count(*) FROM ug) + (SELECT count(*) FROM gg)
    $mcpt$
    INTO mcp_tools_off, mcp_grants;
  END IF;

  -- A separate statement from the apps UPDATE above, which already changed these rows.
  IF EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'apps'::regclass
               AND attname = 'threads_generation' AND NOT attisdropped) THEN
    EXECUTE $threads$
      WITH
        lv AS (SELECT k::jsonb ->> 'a' AS id, (k::jsonb ->> 's')::boolean AS s,
                      (k::jsonb ->> 'g')::bigint AS g
                 FROM pg_temp.live WHERE t = 'apps.threads'),
        nx AS (SELECT x.id,
                      x.store_threads AND COALESCE(lv.s, false) AS s,
                      GREATEST(x.threads_generation, lv.g,
                               CASE WHEN x.store_threads AND lv.id IS NULL
                                    THEN x.threads_generation + 1 END) AS g
                 FROM apps x LEFT JOIN lv ON lv.id = x.id),
        up AS (UPDATE apps x SET store_threads = nx.s, threads_generation = nx.g FROM nx
                WHERE nx.id = x.id
                  AND (x.store_threads, x.threads_generation) IS DISTINCT FROM (nx.s, nx.g)
               RETURNING 1)
      SELECT count(*) FROM up
    $threads$
    INTO apps_threads;
  END IF;

  WITH lv AS MATERIALIZED (SELECT k::jsonb AS j FROM pg_temp.live WHERE t = 'guardrail_locks.active'),
    kept AS (SELECT DISTINCT ON (j ->> 'o', j ->> 'a', j ->> 'p') j FROM lv
              WHERE (j ->> 'u')::timestamptz > now()
                AND EXISTS (SELECT 1 FROM apps WHERE id = j ->> 'a')
                AND EXISTS (SELECT 1 FROM principals WHERE id = (j ->> 'p')::uuid)
              ORDER BY j ->> 'o', j ->> 'a', j ->> 'p', (j ->> 'u')::timestamptz DESC)
  SELECT COALESCE(jsonb_agg(j), '[]') INTO live_locks FROM kept;

  EXECUTE format($unheld$
      SELECT string_agg(format('%%s (policy %%s, app %%s, principal %%s, until %%s)',
                               j ->> 'id', j ->> 'o', j ->> 'a', j ->> 'p', j ->> 'u'), '; ')
        FROM jsonb_array_elements($1) j %s
    $unheld$,
    CASE WHEN has_locks THEN 'WHERE NOT EXISTS (SELECT 1 FROM guardrail_policies g WHERE g.id = j ->> ''o'')' END)
    INTO locks_unheld USING live_locks;
  IF locks_unheld IS NOT NULL THEN
    RAISE EXCEPTION 'the restored copy cannot hold active guardrail lock(s) from the live database, because the backup is older than %: %',
      CASE WHEN has_locks THEN 'their policies' ELSE 'guardrails (migration 2014)' END, locks_unheld
      USING HINT = 'Restore a newer set, or let these callers back in by clearing the locks on the live database first (docs/RECOVERY.md, "Guardrail locks").';
  END IF;

  IF has_locks THEN
    EXECUTE $extend$
      WITH up AS (UPDATE guardrail_locks x
                     SET locked_until = (j ->> 'u')::timestamptz, reason = j ->> 'why'
                    FROM jsonb_array_elements($1) j
                   WHERE x.policy_id = j ->> 'o' AND x.app_id = j ->> 'a'
                     AND x.principal_id = (j ->> 'p')::uuid
                     AND x.cleared_at IS NULL AND x.locked_until > now()
                     AND x.locked_until < (j ->> 'u')::timestamptz
                  RETURNING 1)
      SELECT count(*) FROM up
    $extend$
    INTO locks_extended USING live_locks;
    -- The copy may hold the same lock as cleared or expired when live is itself an older restore.
    EXECUTE $add$
      WITH ad AS (INSERT INTO guardrail_locks (id, policy_id, app_id, principal_id, reason, locked_until, created_at)
                  SELECT (j ->> 'id')::uuid, j ->> 'o', j ->> 'a', (j ->> 'p')::uuid, j ->> 'why',
                         (j ->> 'u')::timestamptz, (j ->> 'n')::timestamptz
                    FROM jsonb_array_elements($1) j
                   WHERE NOT EXISTS (SELECT 1 FROM guardrail_locks x
                           WHERE x.policy_id = j ->> 'o' AND x.app_id = j ->> 'a'
                             AND x.principal_id = (j ->> 'p')::uuid
                             AND x.cleared_at IS NULL AND x.locked_until > now())
                  ON CONFLICT (id) DO UPDATE SET locked_until = EXCLUDED.locked_until,
                    cleared_at = NULL, cleared_by = NULL
                  RETURNING 1)
      SELECT count(*) FROM ad
    $add$
    INTO locks_added USING live_locks;
  END IF;

  -- The warning goes first, so the summary stays the last line.
  RETURN CASE WHEN no_operator THEN E'WARNING: no enabled operator is left in the restored copy. After promoting, run the bootstrap-operator CLI for one; it also enables that principal (docs/RECOVERY.md, "No enabled operator").\n' ELSE '' END || format(
    'revocations applied: %s grant(s) removed, %s group(s) removed, %s operator(s) demoted, %s principal(s) disabled, %s app(s), %s resource(s) and %s connection(s) turned off, %s app(s) protected, %s connection(s) kept off private networks, %s API key(s) revoked, %s app(s) with conversation storage reconciled, %s guardrail lock(s) carried over, %s MCP upstream(s) turned off or kept off private networks, %s MCP tool approval(s) revoked',
    legacy_grants + grp_grants + mcp_grants,
    grp_rows,
    demoted_ops,
    disabled_principals,
    apps_off,
    res_off,
    conns_off,
    apps_prot,
    conns_pub,
    keys_revoked,
    apps_threads,
    locks_extended + locks_added,
    mcp_upstreams_off,
    mcp_tools_off
  );
END;
$revocations$;
SELECT pg_temp.apply_revocations();

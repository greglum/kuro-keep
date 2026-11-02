-- When each release was last made active. `activated_at` keeps the first activation, which
-- gates `/_r/<release>/` serving; this column moves on every activation, rollbacks included, so
-- the release list can say since when the live release has served. Backfilled for each app's
-- active release from its newest successful `release.activate` audit event, else its first
-- activation.
ALTER TABLE releases ADD COLUMN last_activated_at timestamptz;

UPDATE releases r
   SET last_activated_at = coalesce(
         (SELECT max(e.at) FROM audit_events e
           WHERE e.action = 'release.activate' AND e.outcome = 'success'
             AND e.target_kind = 'app' AND e.target_id = r.app_id
             AND e.detail ->> 'release' = r.release_id),
         r.activated_at)
  FROM apps a
 WHERE a.id = r.app_id AND a.active_release = r.release_id AND r.state = 'validated';

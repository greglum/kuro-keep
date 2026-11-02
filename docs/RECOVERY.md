# Recovery

Three recovery operations exist, and they are separate. Pick the smallest one that fixes the
problem.

| Problem | Operation | Touches |
| --- | --- | --- |
| A new server build misbehaves | Image rollback | The container image only |
| A new frontend release misbehaves | Frontend rollback | `apps.active_release` only |
| The control database or artifact disk is lost or corrupt | Database and artifact restore | Everything, from a backup |

## Image rollback

Deploy the previous image by its recorded digest. Migrations only move forward, so the older
image cannot run on a newer schema: `promote.sh rollback` refuses a rollback across a schema
change, and the way back is a restore (below). Grants, releases, sessions and accounting stay as they are. A promotion that changes
the schema and then fails leaves the server and Caddy stopped instead of starting the previous
image; its output names the recovery set it took first. It also renames `.env` to `.env.failed`,
so neither a reboot nor another promotion starts the failed image. To recover:

1. Put the previous files back: copy `config/middleware.toml.prev`, `site.env.prev` and
   `.env.prev` over the live files (`.env.prev` holds the old site.env and the old
   `MIDDLEWARE_IMAGE`), and point `current` at `releases/<hex digest>` of the image in
   `state/current` (the directory name has no `sha256:` prefix).
2. Start only PostgreSQL if it is not running (after a reboot it is not):
   `docker compose --project-directory /srv/middleware -f /srv/middleware/current/compose.yaml up -d postgres`.
3. Restore from the recovery set (below), then `systemctl restart middleware`. Use `restart`, not
   `start`: the unit is a oneshot that stays active once it has run, and the failed promotion
   stopped the containers with compose, not systemd, so `start` on an active unit does nothing.
   (After a reboot the unit may be inactive, for example while `.env` is `.env.failed`; `restart`
   covers both cases.)

## Frontend rollback

Activate the earlier release through the console or
`POST /api/v1/admin/apps/{app}/activate` with `{release, expected_version}`. A stale
`expected_version` returns `409 conflict`; reload and retry. Pages already open keep loading their
own release's files from `/_r/<release>/`, so nothing breaks mid-session. Rollback never changes
grants: access revoked after the release was built stays revoked.

## Backups

`middleware backup` writes a recovery set into an empty directory:

- `control.dump`: `pg_dump --format=custom` of the control database, taken on an exported
  repeatable-read snapshot.
- `artifacts.tar`: every release directory that snapshot lists as `validated` (the active release
  included), as `<app>/<release>/...`.
- `recovery-manifest.json`: SHA-256 and size of each part, the latest applied migration version,
  the release list, the active release per app, the snapshot id, and `snapshot_at`: the UTC start
  of the snapshot transaction. `snapshot_at` is the moment the restored state describes; the
  steps below measure from it.

`pg_dump` must be on `PATH` (or named by `MW_PG_DUMP`) and at least the server's major version.
It gets the full connection URI without the password; the password goes through `PGPASSWORD`,
never the command line.

Before trusting a set, run `middleware verify-backup <dir>`. It recomputes every digest and fails
on any mismatch. Copy the whole directory off the host; a set is only useful complete.

## Interrupted uploads

A restart during an upload clears the staging directory. An upload still arriving or extracting
has no row yet, so nothing is listed. One that had finished extracting has a row, which the
restart closes as `rejected` ("upload interrupted by a restart"). If its files had already been
moved into `artifacts/<app>/<release>/`, startup removes them before closing the row. Either way,
upload the same release id again; nothing needs removing by hand.

## Database and artifact restore

Restore is an explicit operator procedure. Always restore into an isolated database and an
isolated artifact directory first, never over the live ones.

1. Verify the set: `middleware verify-backup <dir>`.
2. Create an empty database owned by the control role, add pgvector as the superuser (it is not a
   trusted extension, so the control role cannot), then restore into it as the control role.
   `--no-comments` skips `COMMENT ON EXTENSION`, which only the extension's owner may run:
   ```
   psql -U postgres -c 'CREATE DATABASE mw_restore OWNER mw_control'
   psql -U postgres -d mw_restore -c 'CREATE EXTENSION vector'
   pg_restore --no-owner --no-comments --exit-on-error \
     --dbname=postgres://mw_control@<host>/mw_restore <dir>/control.dump
   ```
3. Before anything starts against it, remove every session and preview from the backup, and hold
   every resource that does paid work: model resources, and vector resources on a managed search
   connection (Azure AI Search, Bedrock Knowledge Bases, Vertex AI Search), whose queries are
   priced and reserved on the vector resource itself:
   ```sql
   DELETE FROM sessions; DELETE FROM login_flows;
   DELETE FROM preview_tokens; DELETE FROM preview_access;
   UPDATE resources r SET enabled = false
    WHERE r.enabled
      AND (r.kind = 'model'
       OR (r.kind = 'vector' AND EXISTS (
             SELECT 1 FROM resource_revisions v
               JOIN connections c ON c.id = v.config->>'connection'
              WHERE v.resource_id = r.id AND v.revision = r.current_revision
                AND c.protocol IN ('azure_ai_search', 'bedrock_kb', 'vertex_ai_search'))))
   RETURNING r.id;
   ```
   Save the ids it returns: only resources that were enabled in the backup, so step 9 does not
   turn on one an operator had disabled. Everyone signs in again. Those resources stay disabled until
   `idempotency_window_secs` (24 hours by default) has passed since `snapshot_at`. Idempotency
   keys used after the snapshot are missing from the dump, so a client retrying one sooner would
   dispatch paid work a second time. Other vector resources need no hold: a pgvector or store search
   pays only for its query embedding, which is reserved on the embedding model resource.
4. Extract the artifacts into an empty directory on the same filesystem as the staging directory
   (releases are moved in by rename):
   `mkdir <artifacts> && tar -xf <dir>/artifacts.tar -C <artifacts>`.
5. Write a separate config whose `database_url`, `artifacts_dir` and `staging_dir` point at the
   restored copies, with non-production hosts. Start the server with it. Startup applies any newer
   migrations, closes uploads that were mid-flight, and marks every paid operation that was
   `reserved` or `dispatched` as `unresolved`.
6. Check the restored state in the console: active release per app (compare with
   `recovery-manifest.json`), grants, and the unresolved operations list.
7. Reconcile each `unresolved` operation against the provider's own usage records, with a
   reason. Never rerun it: the provider may already have charged for it.
8. Re-apply revocations (next section).
9. Only then promote: stop the live server, point the production config at the restored database
   and artifact directory, and start it. Re-enable exactly the ids step 3 returned once its window
   has passed.

### Restored grants are the backup's grants

A restore brings back the grants, publishers, operator flags and app settings exactly as they
were when the backup was taken. Any access revoked after that moment is granted again by the
restore. Restore is therefore never an access rollback, and never a way to undo a grant change.

After every restore, re-apply each revocation made at or after the backup's `snapshot_at`: removed
user-app access, app-resource and user-resource grants, publisher grants, operator demotions and
disabled apps or resources. Take the list from the live database's `audit_events` if it still
exists, or from exported audit logs. Do this before promoting (step 9). A demoted operator who is
still listed in the config's `bootstrap_operators` is made an operator again at the next start, so
remove them from that list first.

### What a restore cannot recover

- Uploads and activations after the backup. Upload the releases again; the release ids are free.
- Public egress counts after the backup. The month's count restarts from the backed-up value.
- Paid operations started after the backup. Their provider charges exist but no record does;
  check the provider's usage for the gap.

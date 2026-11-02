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
3. Restore from the recovery set the promotion named (below: `recovery.sh restore <stamp>`; if
   `current/host/` predates `recovery.sh`, run the failed release's copy in
   `releases/<hex digest>/host/`). That builds the copy only; follow restore steps 5 to 9 below.
   Step 9's `recovery.sh promote` restarts the server with `systemctl restart`. Use `restart`, not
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

A recovery set is three files in one directory:

- `control.dump`: `pg_dump --format=custom` of the control database, taken on an exported
  repeatable-read snapshot.
- `artifacts.tar`: every release directory that snapshot lists as `validated` (the active release
  included), as `<app>/<release>/...`.
- `recovery-manifest.json`: SHA-256 and size of each part, the latest applied migration version,
  the release list, the active release per app, the snapshot id, and `snapshot_at`: the UTC start
  of the snapshot transaction. `snapshot_at` is the moment the restored state describes; the
  steps below measure from it.

`deploy/host/backup.sh` writes one with `recovery.sh set`, which works in two steps. `middleware
backup <dir>` exports the snapshot, prints `snapshot <id> <database>` and waits. The host then runs `pg_dump`
in the postgres container on that snapshot, as the control role over the container's socket, and
writes its output into the set through the middleware container. Only then does it send `done`,
and the backup writes the tar and the manifest. Without `done` the backup fails. The middleware
image has no PostgreSQL client, so the dump always comes from the server's own version.

`middleware verify-backup <dir>` recomputes every digest and fails on any mismatch; `backup.sh`
runs it before uploading. Copy the whole directory off the host; a set is only useful complete.

## Interrupted uploads

A restart during an upload clears the staging directory. An upload still arriving or extracting
has no row yet, so nothing is listed. One that had finished extracting has a row, which the
restart closes as `rejected` ("upload interrupted by a restart"). If its files had already been
moved into `artifacts/<app>/<release>/`, startup removes them before closing the row. Either way,
upload the same release id again; nothing needs removing by hand.

## Database and artifact restore

Restore is an explicit operator procedure. Always restore into an isolated copy first, never over
the live database and artifacts: the database `mw_restore`, and `data/restore/artifacts` and
`data/restore/staging` (`/var/lib/middleware/restore/` in the container). On the host, as root:

| Task | Command |
| --- | --- |
| Prove a set restores (a drill: the copy is removed afterwards) | `bash /srv/middleware/current/host/recovery.sh drill <stamp>` |
| Restore a set to promote it | `bash /srv/middleware/current/host/recovery.sh restore <stamp>` |
| Point the live server at that copy (step 9) | `bash /srv/middleware/current/host/recovery.sh promote <stamp>` |

`<stamp>` is the set's UTC directory name, from `aws s3 ls s3://<bucket>/backups/` or
`ls /srv/middleware/data/backups`. A set the host no longer keeps is copied in from S3 with the
instance role. PostgreSQL must be running; the middleware server need not be. All three hold
`state/promote.lock`. `drill` and `restore` refuse to start when `mw_restore` or `data/restore` exists or when the
live `secrets/control_db_url` names `mw_restore`. To remove a copy you no longer need:
`docker compose --project-directory /srv/middleware -f /srv/middleware/current/compose.yaml exec -T postgres psql -U postgres -c 'DROP DATABASE mw_restore'`,
then the same prefix with `run --rm --no-deps -T --entrypoint rm middleware -rf /var/lib/middleware/restore`.

The command does steps 1 to 4 and then checks the copy against `recovery-manifest.json`: the
migration version, every app's active release, and a directory for every listed release. Any
failure removes the copy; `drill` removes it after the checks pass too.

1. Verify the set's digests with `middleware verify-backup`.
2. Create `mw_restore` closed to other roles, add pgvector as the superuser while it still owns
   the database (it is not a trusted extension), hand the database to the control role, and run `pg_restore --no-owner --no-comments --exit-on-error` in the
   postgres container as the control role. `--no-comments` skips `COMMENT ON EXTENSION`, which
   only the extension's owner may run.
3. Remove every session and preview, and hold every resource that does paid work: model resources,
   and vector resources on a managed search connection (Azure AI Search, Bedrock Knowledge Bases,
   Vertex AI Search), whose queries are priced and reserved on the vector resource itself. Only
   resources enabled in the backup are held, so step 9 does not turn on one an operator had
   disabled. The statement that re-enables exactly those is written to
   `state/restore-<stamp>.reenable.sql`. Everyone signs in again. Those resources stay disabled
   until `idempotency_window_secs` (24 hours by default) has passed since `snapshot_at`.
   Idempotency keys used after the snapshot are missing from the dump, so a client retrying one
   sooner would dispatch paid work a second time. Other vector resources need no hold: a pgvector
   or store search pays only for its query embedding, which is reserved on the embedding model
   resource.
4. Extract the artifacts into `data/restore/artifacts`, on the same filesystem as
   `data/restore/staging` (releases are moved in by rename).

The rest needs judgement, so it stays by hand:

5. Start a server on the copy: a separate config whose `database_url` names `mw_restore`, with
   `artifacts_dir = "/var/lib/middleware/restore/artifacts"`,
   `staging_dir = "/var/lib/middleware/restore/staging"` and non-production hosts. Startup applies
   any newer migrations, closes uploads that were mid-flight, and marks every paid operation that
   was `reserved` or `dispatched` as `unresolved`.
6. Check the restored state in the console: grants and the unresolved operations list (the
   command already compared the active releases with the manifest).
7. Reconcile each `unresolved` operation against the provider's own usage records, with a
   reason. Never rerun it: the provider may already have charged for it.
8. Re-apply revocations (next section).
9. Only then promote: `recovery.sh promote <stamp>`. It refuses unless `mw_restore` holds that set
   (`restore` names it in the database's comment once every check passes). It changes the database name in `secrets/control_db_url` to `mw_restore`, sets
   `artifacts_dir` and `staging_dir` in `config/middleware.toml` to the paths in step 5, keeps the
   old files as `*.pre-restore`, and runs `systemctl restart middleware`. A later `promote.sh` run
   with `--config` replaces `config/middleware.toml`, so that config must carry the restore
   directories too, or the server would read the old artifacts against the restored database. Once the window has
   passed, re-enable the held resources:
   `docker compose --project-directory /srv/middleware -f /srv/middleware/current/compose.yaml exec -T postgres psql -U mw_control -d mw_restore < /srv/middleware/state/restore-<stamp>.reenable.sql`.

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

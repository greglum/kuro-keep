# Operations

Running the middleware on one host with Docker Compose. The scripts are the procedure; this page
says which to run and what they guarantee. Hostnames here are placeholders. Restore and the
three kinds of rollback are in [RECOVERY.md](RECOVERY.md); the contract is
[ARCHITECTURE.md](ARCHITECTURE.md). One host is not highly available.

| Task | Run | Details in |
| --- | --- | --- |
| Build and smoke-check an image | `deploy/publish.sh build` | the script header |
| Publish it | `deploy/publish.sh push` | the script header |
| Deploy a digest | `deploy/promote.sh promote <repo@sha256:...> [--config f] [--site-env f]` | `deploy/promote.sh`, `deploy/host/apply-release.sh` |
| Roll back the image | `deploy/promote.sh rollback` | below |
| Publish a frontend release (and activate it) | `deploy/publish-frontend.sh <app> <archive.tar.gz> [--activate] [--host <app-host>]` | the script header, "Frontend releases" below |
| Create or update an app without the console | on the host: `docker compose ... exec -T middleware middleware app-ensure <app> <name> <public\|protected>` | ARCHITECTURE.md, "Operations" |
| Take a recovery set now | on the host: `bash /srv/middleware/current/host/backup.sh` | `deploy/host/backup.sh` |
| Restore | RECOVERY.md, "Database and artifact restore" | |

## Host layout

`/srv/middleware` is the encrypted data volume: `site.env` (hostnames, ACME contact, backup
bucket; no secrets), generated `.env` (adds `MIDDLEWARE_IMAGE`), `config/middleware.toml`
(secret references only), `secrets/` (one value per file), `releases/<digest>/` (the compose,
proxy, init and backup files extracted from that image), `current ->` the active one, `data/`
(artifacts, staging, `incoming/` for archives being published, local recovery sets), `pgdata/`, `caddy/`, and `state/` (`current`,
`previous`, `rejected`, `history`, `promote.lock`, `egress-quota`). `middleware.service` starts
the stack at boot; Compose restarts a failing container at most five times.

At shutdown its `compose stop` runs under systemd's default 90 s stop timeout, while the
middleware may take up to its 70 s stop grace and PostgreSQL up to 60 s after it. If systemd
times out it kills only the `compose` client; dockerd keeps stopping each container within its own
grace, and PostgreSQL recovers from its WAL if it is cut short. Set `TimeoutStopSec=150` in the unit
(`infra/terraform/envs/middleware/user_data.sh.tftpl`) at the next planned instance rebuild: any
edit to that template replaces the instance on the next apply (`user_data_replace_on_change`).

## First-time setup

Prerequisites: DNS A records for every host, and **CAA records that allow Caddy's certificate
authority** (Let's Encrypt by default); without them no certificate is issued.

1. **Database passwords** are generated on the host at first boot, while `pgdata/` is empty:
   `secrets/postgres_password`, `control_db_url` and `sql_reader_url` (random hex, so URL-safe),
   owned 999 or 999:10001 and readable only by the containers that need them. They exist nowhere
   else. If the data volume ever holds a database but not these files, restore the files (they
   are not in the recovery set) or recover per RECOVERY.md; generating new ones locks the
   middleware out.
2. **OIDC client secret:** when `site.env` sets `OIDC_SECRET_PARAMETER` (an SSM SecureString)
   and `BACKUP_REGION`, every promotion reads it with the instance role and writes
   `secrets/oidc_client_secret` (0400, uid 10001) without printing it. Otherwise create that
   file by hand in an SSM Session Manager shell; never pass a secret through Run Command, which is
   logged.
3. **First operator:** their `(issuer, subject)` goes in `bootstrap_operators`. The host refuses a
   config or site.env that contains the exact, case-sensitive text `REPLACE-`, which marks the
   identity values in the example config (`client_id` and the operator subject). The `issuer` and
   the `*.example.test` hosts and public URLs must be replaced too but carry no marker: an
   unreplaced issuer fails OIDC discovery, and an unreplaced host never receives requests. An empty `bootstrap_operators` is accepted
   and starts with no operator. (`middleware bootstrap-operator <issuer> <subject>` in the container
   also works.)
4. Promote the first image with `--config` and `--site-env`. PostgreSQL runs
   `deploy/postgres/initdb/10-roles.sh` once, on the empty data directory.

## What a promotion guarantees

`apply-release.sh` holds `state/promote.lock` for the whole run (a second promotion or a backup
fails at once; nothing clears the lock by hand). Before anything live changes it pulls by digest,
checks `linux/arm64`, stages new config and site.env as `*.next` and runs the new image's
`check-config` on the config. site.env gets only the `REPLACE-` check and, when it names
`OIDC_SECRET_PARAMETER`, the `BACKUP_REGION` check. If the image's `io.middleware.schema` label differs from the running
image's, it takes a recovery set with the running image first and stops if that fails.
Then it swaps config, site.env, `.env` and `current` (keeping `*.prev` of the three files and
the old `current` target for the run), waits for
health, recreates Caddy when the Caddyfile it serves differs from the new release's (the file is
bind-mounted through `current`, so a running Caddy keeps the old one), and checks `/readyz` and
`x-mw-release` through Caddy. An image change must not change
the active frontend release; if the header changes, or anything fails, it restores the previous
files and release and exits non-zero. After a schema change it does not: the new image may already
have migrated the database, which the previous image refuses, so it stops the server and Caddy
(PostgreSQL stays up for the restore), leaves the new release's files in place, prints the
recovery set it took, and exits non-zero; restore per RECOVERY.md.
`bash deploy/host/tests/apply-release-probe.sh` checks these failure paths (bad config, unhealthy
image with and without a schema change, bad Caddyfile) on a laptop: it runs the real script against
a temporary `MW_ROOT` with stub `docker` and `curl`. Production never sets `MW_ROOT`. `promote.sh` repeats both checks through public DNS. It assumes its roles for
15 minutes and assumes them again while it waits, so a long promotion does not outlive them.

Two servers never run at once. The Compose file runs one `middleware` service with no rolling
update, so `docker compose up` stops the old container (SIGTERM, then SIGKILL after the 70 s
`stop_grace_period`) before it starts the new one; the Kubernetes manifest uses `Recreate` for
the same reason. Server startup relies on this: it clears the staging directory and closes every
`staged` row, which would break an upload still running in another server on the same data
directory. So never start a second `serve` against the same `data/`. A console upload still
arriving when a promotion restarts the server is lost: a 1 GiB body can take up to about
17 minutes and the stop allows 70 seconds. It has no release row yet, so the client sees only
its connection close and the new server deletes its staging file. An upload the restart caught
while extracting has no row yet either. One caught after extraction, while its files were moved
into place, is listed as rejected with "upload interrupted by a restart". Upload either
again afterwards. `release-stage` is not affected, since
`stage-frontend.sh` holds `state/promote.lock` too and startup waits for its staging lock.

## Image rollback

`deploy/promote.sh rollback` returns to `state/previous` and records the image it left in
`state/rejected`. `previous` does not move, so a second rollback is refused instead of
redeploying the bad image; to go anywhere else, promote an explicit digest from
the release lock (`MW_RELEASES_LOCK`; this repository keeps it at
`infra/terraform/envs/middleware/releases.lock`, and a standalone export defaults to
`deploy/releases.lock`). Rollback across a schema change is refused: restore instead
(RECOVERY.md). A promotion from a registry other than the running image's is refused; moving
registries is a deliberate host change (edit `state/current`). Grants, releases and unresolved
paid operations are untouched. Frontend and
configuration rollback: RECOVERY.md and the `*.prev` files above.

### Keeping rollback images pullable

The registry keeps the newest 10 tagged images and never expires tags starting with `keep-`.
After each successful run `promote.sh` tags the current digest `keep-current-<digest12>` and the
previous one `keep-prev-<digest12>`, and removes older `keep-current-`/`keep-prev-` tags. So the
two digests a host can be asked to run always survive the lifecycle, however many images are
published in between, and a replacement host can pull them cold by digest. To protect another
image (for a longer rollback), add a `keep-<reason>` tag by hand. Proof of a cold pull after
retention is a pending check (#832).

## Frontend releases

`deploy/publish-frontend.sh` publishes a `middleware pack` archive without a browser session. It
reads the release id from the archive's `manifest.json`, uploads to
`s3://<bucket>/artifacts/<app>/<release>.tar.gz` with the publisher role (create-only, SHA-256
checked by S3), then runs `deploy/host/stage-frontend.sh` through SSM with the deployer role. The
host script holds `state/promote.lock` (so it never overlaps a promotion or backup), downloads the
archive into `data/incoming/` (entered by its physical path and made root-owned, so a symlink the
container plants there cannot redirect root's writes), checks its SHA-256, and runs `middleware release-stage` in the
container. With `--activate` it reads `release_version`, activates with it (compare-and-set), and
checks `x-mw-release: <app>@<release>` on `https://<host>/` through Caddy; the local script repeats
that check through public DNS. A protected app redirects anonymous requests to sign-in without the
header, so the check is reported as skipped there. Every step is audited with `"source": "cli"`.
Release ids are immutable: a second publish of the same id fails at staging. Archives in S3 expire
after 30 days. To go back, activate the previous release (the script prints it) from the console
or with `middleware release-activate`.

## Backups

`mw-backup.timer` runs `current/host/backup.sh` daily (about 03:17 UTC); promotions run it before
a schema change. Each run writes `middleware backup`, checks it with `middleware verify-backup`,
uploads the three files to `s3://<bucket>/backups/<UTC stamp>/` create-only (`If-None-Match: *`;
the host cannot replace or delete objects) with SHA-256 checksums S3 verifies, then writes the
`BackupSucceeded` metric. Sets live 21 days, then 21 more as noncurrent versions. The script runs as
root over files the container writes, so root never opens the set on the host: it reads each file
through the container (`cat` as the container user, so a symlink resolves inside the container,
never to a host file) into a root-only directory under `state/`, and checks, hashes and uploads
only that copy, capped at half the data volume's free space (at most 8 GiB per file). It keeps
the two newest local sets by deleting only real directories named exactly like a stamp, passed
NUL-separated, from inside `data/backups` after checking it is a real directory at its own path;
if `data/backups` or `data` is a symlink, the script refuses to prune and exits non-zero. That happens after the set is uploaded and
the metric sent, so the freshness alarm stays quiet: only `systemctl status mw-backup.service`
and the journal show it, and a schema-change promotion that called the backup stops. The
script stops itself after 30 minutes (`timeout`), so a hung run cannot hold the promotion lock; a
stopped run removes its copy, and the next run removes any `state/backup-upload.*` directory a
killed run left behind.

Free space: a run needs room on the data volume for the new set in `data/backups/` (written by
`middleware backup`) plus a copy of its largest file in `state/`, one file at a time. Each copy
must fit in half the free space left at that moment, and never more than 8 GiB. So the volume
needs free space of at least the set's size plus twice the size of `artifacts.tar`, usually its
largest file. Check with `df -h /srv/middleware` and `du -sh /srv/middleware/data/backups/*`.

Freshness: the deployment's backup-freshness alarm (on the `BackupSucceeded` metric) emails when
no verified set arrived in two days. To check by hand: `systemctl status mw-backup.timer
mw-backup.service` on the host (or `journalctl -u mw-backup.service`), or
`aws s3 ls s3://<bucket>/backups/ | tail -n 3`. A failed backup never counts as success. If the
log says `artifacts.tar is larger than N bytes; nothing more uploaded`, the set was written and
verified on the host but not copied off it: `recovery-manifest.json` and `control.dump` may be in
S3 under that stamp, but the set is incomplete and no metric was sent, so the alarm is right. Free
space on the data volume (remove old releases or artifacts), or grow it, then run the backup by
hand. If artifacts.tar is above 8 GiB, the cap in `deploy/host/backup.sh` has to change in a
release; do not copy the set off by hand as root.

## Routine checks

- `docker compose --project-directory /srv/middleware -f /srv/middleware/current/compose.yaml ps`
  and `... logs --since 1h middleware`. The proxy's access log drops query strings, cookies,
  authorization and forwarding headers and truncates client addresses.
- Disk: `df -h /srv/middleware /`. Below `min_free_disk_bytes` the middleware refuses paid work.
  An upload needs free space of at least `min_free_disk_bytes + upload_compressed_bytes` to start
  receiving (3 GiB with the production config) and `min_free_disk_bytes + upload_unpacked_bytes`
  to start extracting (5 GiB), else `503 storage_pressure`; plan for 6 GiB so one upload can
  hold both its archive and its files. Each other upload in progress adds its reservation to
  those thresholds (1 GiB per body still arriving, 3 GiB for the one extracting), measured
  after an upload's own archive is on disk. So on a volume sized for one upload, a second body
  started during a first is admitted (it needs 4 GiB), and the first upload's extraction then
  needs 6 GiB beside its own archive and gets `503 storage_pressure`: upload it again once the
  second finishes. The server receives at most 4 bodies at once and 2 per principal, else
  `503 overloaded`, so slow bodies cannot hold every slot. `middleware release-stage` cannot
  see the server's reservations, nor the server its extraction, so the CLI needs
  `min_free_disk_bytes + upload_compressed_bytes + upload_unpacked_bytes` (6 GiB) to start
  extracting. That covers one console body arriving meanwhile; more than one can still bring
  free disk below `min_free_disk_bytes`. Extraction runs one upload at a time. `middleware
  release-stage` tries 5 times (4 retries over about 30 s) while another upload is extracting
  (`503 overloaded`), then fails with a message saying so.
  Validated releases keep their files until retired, and the hourly prune removes a retired
  release's files only `retention_days` (30) after it is retired. To free space now after
  `503 storage_pressure`: retire the release, then remove `data/artifacts/<app>/<release>/` by
  hand. That is safe: a retired release never serves or activates again, and backups copy only
  validated releases.
- Egress: `/usr/local/libexec/mw-egress-quota status`. Past the monthly quota the host drops its
  replies to visitors on ports 80 and 443 until the 1st (UTC). Calls the containers make (OIDC,
  ACME, backups, model providers) and SSM are not counted or blocked. Raising the quota is a cost
  decision; record the reason before `nft reset quota inet mw_egress web_out`.
- App origins answer `503 egress_budget_exhausted` past `public_egress_budget_bytes`.
- Model spend is bounded by each app's allowance (`PUT /api/v1/admin/budgets/{app}`) and, when
  set, by `limits.model_monthly_cost_micros`, a monthly ceiling across every app checked at
  reservation (`429 allowance_exhausted`). It is off by default; set it on any deployment with priced models.
- No container can reach the instance metadata service: the host drops forwarded traffic to it
  (`metadata_guard`) and the hop limit is 1. Host scripts use the instance role.

## Cutover from a previous host

1. **Candidate.** Serve the app on a separate host name and prove the release identity on a
   cache-miss request, routes, redirects, media ranges, headers, anonymous refusal on console and
   preview, and a restore drill.
2. **Prepare.** Confirm CAA allows this host's CA for the apex and www, who owns those records and
   certificate now, and what removing that ownership does. Write down the rollback commands and how
   long a rollback takes (re-issuing the old host's certificate is not instant).
3. **Switch.** Remove the previous owner's claim (never two owners), create apex and www records,
   add the apex to `MIDDLEWARE_HOSTS` and `[[origins]]` and www to `REDIRECT_HOSTS`, and promote
   the same digest with the new config and site.env.
4. **Verify through public DNS:** certificates, www 301, `x-mw-release`, external APIs and CORS.
5. **Roll back** on TLS errors, `readyz` failing for 5 minutes, a wrong `x-mw-release`, broken
   routes or media, or a failing integration: reverse step 3 and verify the previous host.
6. Keep the previous host deployable for the priced rollback window; retire it separately.

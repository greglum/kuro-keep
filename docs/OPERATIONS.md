# Operations

Running Kurokeep on one host with Docker Compose. The scripts are the procedure; this page
says which to run and what they guarantee. Hostnames here are placeholders. Restore and the
three kinds of rollback are in [RECOVERY.md](RECOVERY.md). `deploy/promote.sh` and `deploy/host/apply-release.sh`
handle explicit digest promotions, and `deploy/host/pull-update.sh` automates digest-pinned OCI
registry polling via `deploy/host/kurokeep-update.timer`. One host is not highly available.

## Pull-to-deploy from an OCI registry (GHCR / Quay / ECR)

Hosts can poll an OCI container registry (GHCR, Quay, or ECR) using `deploy/host/pull-update.sh`,
`deploy/host/kurokeep-update.service`, and `deploy/host/kurokeep-update.timer`.

For `*.dkr.ecr.*.amazonaws.com` refs, `pull-update.sh` writes `config.json` with the
`ecr-login` entry in `credHelpers` under `${DOCKER_CONFIG:-/etc/middleware/docker}`
before registry inspection and Cosign verification. The default path lets ECR
polling work with systemd `ProtectHome=true`.

1. **Digest resolution**: When `docker buildx` is available, `pull-update.sh` inspects `KUROKEEP_IMAGE_REF` (or `IMAGE_REF` in `site.env`) via `docker buildx imagetools inspect` and records the top-level OCI index/manifest `sha256` digest so `docker pull` selects the `MW_PLATFORM` variant cleanly without downloading layers on a no-op; without `buildx`, it pulls `--platform "$MW_PLATFORM"` and records the repo digest from `docker image inspect`. It skips no-ops if already on `state/current` and refuses if `.env.failed` exists from an interrupted schema migration.
2. **Optional Cosign verification**: Set `KUROKEEP_VERIFY_COSIGN=1` (with `KUROKEEP_COSIGN_KEY` or
   `COSIGN_OIDC_ISSUER` / `COSIGN_IDENTITY_REGEXP`) to require cryptographic signature verification
   before promotion. When the identity regexp is unset, the default matches release-workflow
   certificates for both `greglum/kurokeep` and `greglum/kuro-keep`. A custom
   `KUROKEEP_COSIGN_IDENTITY_REGEXP` that names only one of those repositories must accept both
   (for example `kuro-?keep`) until every running digest was signed after the rename.
3. **Atomic swap and rollback**: `pull-update.sh` calls `deploy/host/apply-release.sh promote
   <repo@sha256:...> <verify-host>`, reusing `state/promote.lock`, `check-config`, pre-schema
   backup, `/readyz` health check, and automatic rollback guarantees below. On a non-schema
   promotion failure in automatic mode (`KUROKEEP_AUTO_UPDATE=1`), `apply-release.sh` restores
   the previous release and records the failed digest in `state/rejected` so the update timer
   does not retry it (manual `deploy/promote.sh` promotions remain allowed). Run
   `bash deploy/host/tests/pull-update-probe.sh` and
   `bash deploy/host/tests/apply-release-probe.sh` to verify these paths offline.

| Task | Run | Details in |
| --- | --- | --- |
| Build and smoke-check an image | `deploy/publish.sh build` | the script header |
| Publish it | `deploy/publish.sh push` | the script header |
| Deploy a digest | `deploy/promote.sh promote <repo@sha256:...> [--config f] [--site-env f]` | `deploy/promote.sh`, `deploy/host/apply-release.sh` |
| Roll back the image | `deploy/promote.sh rollback` | below |
| Publish a frontend release (and activate it) | `deploy/publish-frontend.sh <app> <archive.tar.gz> [--activate] [--host <app-host>]` | the script header, "Frontend releases" below |
| Create or update an app without the console | on the host: `docker compose ... exec -T middleware kurokeep app-ensure <app> <name> <public\|protected>` | `crates/server/src/cli.rs` |
| Take a recovery set now | on the host: `bash /srv/middleware/current/host/backup.sh` | `deploy/host/backup.sh` |
| Prove a recovery set restores (drill) | on the host: `bash /srv/middleware/current/host/recovery.sh drill <stamp>` | RECOVERY.md, "Database and artifact restore" |
| Restore a recovery set and make it live (restore, then promote) | on the host: `bash /srv/middleware/current/host/recovery.sh recover <stamp>` | RECOVERY.md, "Database and artifact restore" |
| Restore a recovery set into an isolated copy | on the host: `bash /srv/middleware/current/host/recovery.sh restore <stamp>` | RECOVERY.md, "Database and artifact restore" |
| Promote that copy to live | on the host: `bash /srv/middleware/current/host/recovery.sh promote <stamp>` | RECOVERY.md, restore step 6 |
| Turn held paid resources back on (promote schedules it) | on the host: `bash /srv/middleware/current/host/recovery.sh reenable <stamp>` | RECOVERY.md, restore step 8 |

## Upgrading an existing Compose host

1. Disable and stop `kurogate-update.timer`. Confirm no run of `kurogate-update.service`
   is still in progress before changing any settings.
2. Manually verify the signature for the new image digest. Prepare a copy of `site.env`
   with the equivalent `KUROKEEP_*` settings and rename the old exported host settings.
   Promote the verified digest with the new `deploy/promote.sh`, passing the edited copy
   with `--site-env` so the promotion can stage it. Keep the old timer disabled throughout.
3. Install the new service and `kurokeep-update.timer`. Check that the new service uses the
   same signature verification and dry-run settings as the old one, then enable the new timer
   if this host uses automatic updates.

## Host layout

`/srv/middleware` is the encrypted data volume: `site.env` (hostnames, ACME contact, backup
bucket; no secrets), generated `.env` (adds `MIDDLEWARE_IMAGE`), `config/middleware.toml`
(secret references only), `secrets/` (one value per file), `releases/<digest>/` (the compose,
proxy, init and backup files extracted from that image), `current ->` the active one, `data/`
(artifacts, staging, `incoming/` for archives being published, local recovery sets), `pgdata/`, `caddy/`, and `state/` (`current`,
`previous`, `rejected`, `history`, `promote.lock`, `egress-quota`). `middleware.service` starts
the stack at boot; Compose restarts services unless stopped (`restart: unless-stopped`), while `serve` retries transient database connection errors for up to 60 seconds within its 75-second startup budget. If a promotion does not become healthy within the `--wait` timeout, same-schema updates restore the previous release, schema-changing updates stop `middleware` and `caddy` for recovery, and a failed first deployment takes the stack down.

At shutdown its `compose stop` runs under systemd's default 90 s stop timeout, while the
middleware may take up to its 80 s stop grace and PostgreSQL up to 60 s after it. If systemd
times out it kills only the `compose` client; dockerd keeps stopping each container within its own
grace, and PostgreSQL recovers from its WAL if it is cut short. Set `TimeoutStopSec=150` in your
host systemd unit definition at the next planned instance rebuild. In `config/middleware.toml`,
`[limits] shutdown_grace_secs` defaults to `20` and accepts `1` through `86400` seconds.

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
   and `BACKUP_REGION`, each promotion reads the secret with the instance role and stages it as
   `secrets/oidc_client_secret.next` (0400, uid 10001) without printing it. Otherwise create
   `secrets/oidc_client_secret` by hand in an SSM Session Manager shell. Run Command is logged, so
   keep the secret out of it.
3. **First operator:** their `(issuer, subject)` goes in `bootstrap_operators` (empty is accepted
   and starts with no operator; `kurokeep bootstrap-operator <issuer> <subject>` also works; if
   `<subject>` starts with `-`, place options such as `--config` before `--` and pass the
   positional arguments after `--`, for example `kurokeep bootstrap-operator -- <issuer> <subject>`).
   The host refuses a config or site.env containing `REPLACE-`, the marker on `client_id` and the
   operator subject in the example config. The issuer and `*.example.test` hosts carry no marker:
   an unreplaced issuer fails OIDC discovery, an unreplaced host never receives requests.
4. Promote the first image with `--config` and `--site-env`. PostgreSQL runs
   `deploy/postgres/initdb/10-roles.sh` once, on the empty data directory.

### Optional preview HTTPS

Keep the base preview host in the middleware's `kind = "preview"` origin, and remove it from
`MIDDLEWARE_HOSTS` in `site.env`. For a base host of `preview.example.test`, point the wildcard DNS
record `*.preview.example.test` at the proxy. Obtain a trusted wildcard certificate for that name
using DNS-01. Keep its full certificate chain and private key as `fullchain.pem` and `privkey.pem`
in `/srv/middleware/caddy/preview`, with the key readable only by root. Compose mounts this
directory read-only into Caddy. In the same directory, create `site.caddy` and replace the example host:

```caddyfile
*.preview.example.test {
    tls /etc/caddy/preview/fullchain.pem /etc/caddy/preview/privkey.pem
    import access_log
    request_body {
        max_size {$APP_MAX_BODY}
    }
    import to_middleware
}
```

The certificate is operator-managed. After renewing it, replace the PEM files and restart Caddy
to load them. Confirm a newly minted preview opens over HTTPS. Without a `.caddy` file in this
directory, Caddy serves the configured app and console hosts as usual.

## What a promotion guarantees

`apply-release.sh` holds `state/promote.lock` for the whole run (a second promotion or a backup
fails at once; nothing clears the lock by hand). Before anything live changes it pulls by digest,
checks the target platform (`MW_PLATFORM`, defaulting to the host architecture), stages config,
site.env and the SSM OIDC client secret as `*.next`, and runs the new image's
`kurokeep check-config` (site.env gets the `REPLACE-` and `BACKUP_REGION` checks). If the image's
schema label (`io.kurokeep.schema` or legacy `io.middleware.schema`) differs from the running
image's, it takes a recovery set with the running release's backup tools and
stops if that fails. Then it swaps the staged files, updates `.env` and repoints `current`. It
keeps `*.prev` copies for rollback, including `secrets/oidc_client_secret.prev` when the live secret
exists. A change to config, site.env or the secret forces Compose to recreate containers. It waits
for health, recreates Caddy when the Caddyfile changes, and checks `/readyz` and `x-mw-release`
through Caddy. An image change must not change the active frontend release; if the header
changes, or anything fails, it restores the previous files and exits non-zero. After a schema
change it cannot (the previous image refuses the migrated database): it stops the server and
Caddy, keeps PostgreSQL up, prints the recovery set it took, and exits non-zero; restore per
RECOVERY.md. `bash deploy/host/tests/apply-release-probe.sh` checks these failure paths on a laptop
with stub `docker` and `curl` (`MW_ROOT`, which production never sets). `promote.sh` repeats both
checks through public DNS and renews its 15-minute roles while it waits.

Two servers never run at once: Compose stops the old container (80 s `stop_grace_period`) before
it starts the new one, and the Kubernetes manifest uses `Recreate`. Startup clears staging and
closes every `staged` row, so never start a second `serve` against the same `data/`. A console
upload still arriving or extracting when a promotion restarts the server is lost and must be sent
again (`crates/releases/src/lib.rs`); `release-stage` is not affected, since it holds `state/promote.lock` too.

## Image rollback

`deploy/promote.sh rollback` returns to `state/previous` and records the image it left in
`state/rejected`. `previous` does not move, so a second rollback is refused instead of
redeploying the bad image; to go anywhere else, promote an explicit digest from
the release lock (`MW_RELEASES_LOCK`, defaulting to `deploy/releases.lock`). Rollback across a schema change is refused: restore instead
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
image (for a longer rollback), add a `keep-<reason>` tag by hand. Verify cold pulls after
retention runs as part of host maintenance.

## Frontend releases

`deploy/publish-frontend.sh` publishes a `kurokeep pack` archive without a browser session:
S3 upload, then `deploy/host/stage-frontend.sh` through SSM, which holds `state/promote.lock` and
runs `kurokeep release-stage` (the script headers have the steps and their checks). With
`--activate` it activates by compare-and-set and checks `x-mw-release` through Caddy and public
DNS (skipped for a protected app, which redirects to sign-in). While `kurokeep release-stage`
runs, console release uploads return `503 overloaded`. While any console upload is receiving or
staging, `release-stage` retries up to five times over about 30 seconds before exiting with an
error so you can publish again when it finishes (`crates/releases/src/stage.rs`,
`crates/server/src/cli.rs`). Release ids are immutable, and
archives in S3 expire after 30 days. To go back, activate the previous release (the script prints
it) from the console or with `kurokeep release-activate`.

## Backups

`mw-backup.timer` runs `current/host/backup.sh` daily (about 03:17 UTC); promotions run it before
a schema change. Each run writes a set (`kurokeep backup` with `pg_dump` run in the postgres
container; RECOVERY.md, "Backups"), checks it with `kurokeep verify-backup`,
uploads `artifacts.tar`, `control.dump` and `recovery-manifest.json` in that order to
`s3://<bucket>/backups/<UTC stamp>/`. Each upload is create-only (`If-None-Match: *`) and S3
verifies its SHA-256 checksum. The host cannot replace or delete objects. After all three
uploads, the script writes the `BackupSucceeded` metric. Sets live 21 days, then 21 more as
noncurrent versions. The script runs as root over files the container writes. It reads each file
through the container (`cat` as the container user, so a symlink resolves inside the container,
never to a host file) into a root-only directory under `state/`, and checks, hashes and uploads
only that copy, capped at half the data volume's free space and at most 5 GB per file
(5,000,000,000 bytes, S3's single `PutObject` limit). It keeps the two newest local sets by
deleting only real directories named exactly like a stamp, passed
NUL-separated, from inside `data/backups` after checking it is a real directory at its own path;
if `data/backups` or `data` is a symlink, the script refuses to prune and exits non-zero. That happens after the set is uploaded and
the metric sent, so the freshness alarm stays quiet: only `systemctl status mw-backup.service`
and the journal show it, and a schema-change promotion that called the backup stops. The
script stops itself after 30 minutes (`timeout`), so a hung run cannot hold the promotion lock; a
stopped run removes its copy, and the next run removes any `state/backup-upload.*` directory a
killed run left behind.

Free space: a run needs room on the data volume for the new set in `data/backups/` (written by
`kurokeep backup`) plus a copy of its largest file in `state/`, one file at a time. Each copy
must fit in half the free space left at that moment and be at most 5 GB. The volume needs free
space of at least the set's size plus twice the size of its largest file, usually
`artifacts.tar`. Check with `df -h /srv/middleware` and `du -sh /srv/middleware/data/backups/*`.

Freshness: the deployment's backup-freshness alarm (on the `BackupSucceeded` metric) emails when
no verified set arrived in two days. To check by hand: `systemctl status mw-backup.timer
mw-backup.service` on the host (or `journalctl -u mw-backup.service`), or
`aws s3 ls s3://<bucket>/backups/ | tail -n 3`. If the log says
`artifacts.tar is larger than N bytes; nothing more uploaded`, the script leaves the verified
set on the host, uploads nothing to S3 under that stamp, and skips the metric. If the
volume is short on space, retire old releases and remove their artifacts, or grow the volume,
then run the backup by hand. If `artifacts.tar` exceeds 5 GB, reduce the artifacts included in
the set before retrying. Do not copy the set off by hand as root.

## Routine checks

- `docker compose --project-directory /srv/middleware -f /srv/middleware/current/compose.yaml ps`
  and `... logs --since 1h middleware`. The proxy's access log drops query strings, cookies,
  authorization and forwarding headers and truncates client addresses.
- Disk: `df -h /srv/middleware /`. Below `min_free_disk_bytes` the middleware refuses paid work.
  With the production config an upload needs 3 GiB free to start receiving and 5 GiB to start
  extracting; plan for 6 GiB. Concurrent uploads reserve more (`crates/releases/src/upload.rs`).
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
  (`metadata_guard`) and the hop limit is 1. Host scripts use the instance role. Bedrock models and
  Knowledge Bases need host-vended, Bedrock-only credentials: set `KUROKEEP_AWS_CREDENTIALS_DIR` and
  `KUROKEEP_AWS_EC2_METADATA_DISABLED=true` in `site.env` and follow
  [BEDROCK-CREDENTIALS.md](BEDROCK-CREDENTIALS.md). Write the config file before the stack starts.

## OpenTelemetry GenAI export

Optional `[telemetry]` configuration exports OTLP/HTTP JSON (`application/json`) traces to `{endpoint}/v1/traces` and metrics to `{endpoint}/v1/metrics` without altering runtime request latency:

- **Config keys**: `endpoint`, `service_name` (default `"kurokeep"`), `sample_ratio` (0.0 to 1.0, default `1.0`), `export_interval_secs` (1 to 300, default `10`), `export_timeout_secs` (1 to 60, default `5`), `max_queue_size` (default `2048`), `max_batch_size` (default `256`), `allow_private_endpoint` (default `false`), `[telemetry.headers]`, and `[telemetry.resource_attributes]`.
- **Credentials and egress policy**: Collector headers use `SecretRef` (`file:/run/secrets/otel-auth` or `env:...`) marked sensitive in memory. `endpoint` must use `https://` and public IPs unless `allow_private_endpoint = true` (or `dev_insecure_cookies = true`) permits `http://` or private/loopback collectors; link-local and metadata addresses remain blocked via egress pinning.
- **Backpressure and shutdown**: Span capture uses non-blocking `try_send`. If the bounded queue overflows or the collector fails, `kurokeep_telemetry_dropped_total` increments in `GET /api/v1/admin/metrics` while gateway traffic continues normally. Process shutdown flushes queued spans and final cumulative metrics up to the drain grace window.

## Cutover from a previous host

During DNS cutover, switch DNS records first and keep the previous host's domain claim active
through the rollback window. A `www` redirect needs both `REDIRECT_HOSTS` and `REDIRECT_TARGET` in
site.env (`deploy/site.env.example`).

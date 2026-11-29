# KuroGate Helm Chart

Single-replica Helm chart for KuroGate with NetworkPolicy isolation, read-only root filesystem, optional bundled PostgreSQL + `pgvector` StatefulSet, and full runtime config rendering.

## Prerequisites

1. Create the secret named by `existingSecret` (default `kurogate-secrets`) containing:
   - `control_db_url`: PostgreSQL connection string for `mw_control` (defaults to host `postgres:5432` when `postgres.enabled` is `true` for in-place upgrade compatibility; if overriding `postgres.serviceName` at initial install for multi-release namespaces, point at `<postgres.serviceName>:5432` instead, note Kubernetes keeps `StatefulSet.spec.serviceName` immutable after creation; use `sslmode=disable` inside the isolated NetworkPolicy or external `sslmode=verify-full`)
   - `sql_reader_url`: PostgreSQL connection string for `mw_sql_reader`
   - `oidc_client_secret`: OIDC confidential client secret
2. If `postgres.enabled` is `true`, create the secret named by `postgres.existingSecret` (default `postgres-secrets`) containing `postgres_password`, `control_db_url`, and `sql_reader_url`.
3. If `postgres.enabled` is `false` while `networkPolicy.enabled` stays `true`, the default NetworkPolicy permits TCP `5432` egress only to in-namespace pods matching `app.kubernetes.io/name: postgres`. Add an egress NetworkPolicy allowing TCP `5432` to your external PostgreSQL host (or set `networkPolicy.enabled: false` if your cluster manages policies elsewhere).

## Installing

```bash
helm install kurogate oci://ghcr.io/greglum/charts/kurogate \
  --version 0.4.0 \
  --set config.oidc.issuer=https://issuer.example.com \
  --set config.oidc.clientId=kurogate-app
```

For production deployments, set `image.digest` to a verified `sha256:...` digest from the release workflow instead of relying on floating tags.

## Key values

- `serviceAccount.create` / `serviceAccount.name` / `serviceAccount.automountServiceAccountToken`
- `config.connectionSecretsDir`: optional directory for `file:` connection credentials
- `config.oidc.groupsClaim`: optional JWT/userinfo claim name for pre-created group membership sync
- `config.limits.modelMonthlyCostMicros`: optional global monthly USD microdollar ceiling across all apps
- `config.origins[]`: host bindings (`management`, `app`, `preview`) with optional `login: true|false` on app origins

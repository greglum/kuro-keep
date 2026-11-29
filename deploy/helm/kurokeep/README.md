# Kurokeep Helm Chart

Single-replica Helm chart for Kurokeep with NetworkPolicy isolation, read-only root filesystem, optional bundled PostgreSQL + `pgvector` StatefulSet, and core runtime config rendering plus `config.extraToml` for additional TOML settings.

## Prerequisites

1. Create the secret named by `existingSecret` (default `kurokeep-secrets`) containing:
   - `control_db_url`: PostgreSQL connection string for `mw_control` (defaults to host `postgres:5432` when `postgres.enabled` is `true` for in-place upgrade compatibility; if overriding `postgres.serviceName` at initial install for multi-release namespaces, point at `<postgres.serviceName>:5432` instead, note Kubernetes keeps `StatefulSet.spec.serviceName` immutable after creation; use `sslmode=disable` inside the isolated NetworkPolicy or external `sslmode=verify-full`)
   - `sql_reader_url`: PostgreSQL connection string for `mw_sql_reader`
   - `oidc_client_secret`: OIDC confidential client secret
2. If `postgres.enabled` is `true`, create the secret named by `postgres.existingSecret` (default `postgres-secrets`) containing `postgres_password`, `control_db_url`, and `sql_reader_url`.
3. If `postgres.enabled` is `false` while `networkPolicy.enabled` stays `true`, the default NetworkPolicy permits TCP `5432` egress only to in-namespace pods matching `app.kubernetes.io/name: postgres`. Add an egress rule via `networkPolicy.extraEgress` allowing TCP `5432` to your external PostgreSQL host (or set `networkPolicy.enabled: false` if your cluster manages policies elsewhere).
4. **SQL and vector `database_url` secret symlinks**: Kubernetes stores each Secret key as a symlink, and Kurokeep opens resource `database_url` files without following symlinks. Do not point SQL or vector resources at `file:/run/secrets/...`. Instead, inject `KUROKEEP_<NAME>` through `extraEnv` with `valueFrom.secretKeyRef` and reference `env:KUROKEEP_<NAME>` in the resource configuration (`MW_<NAME>` remains accepted as a legacy alias).

## Installing

```bash
helm install kurokeep oci://ghcr.io/greglum/charts/kurokeep \
  --version 0.4.0 \
  --set config.oidc.issuer=https://issuer.example.com \
  --set config.oidc.clientId=kurokeep-app
```

For production deployments, set `image.digest` to a verified `sha256:...` digest from the release workflow instead of relying on floating tags.

## Key values

- `serviceAccount.create` / `serviceAccount.name` / `serviceAccount.automountServiceAccountToken`
- `extraVolumes` / `extraVolumeMounts`: extra Pod volumes and container mounts
- `nodeSelector` / `tolerations` / `affinity` / `topologySpreadConstraints`: Pod scheduling constraints
- `config.connectionSecretsDir`: optional directory for `file:` connection credentials. Because `/etc/middleware` is mounted from the ConfigMap, mount a separate directory outside `/etc/middleware` (for example `/run/connections`) via `extraVolumes` and `extraVolumeMounts`. Since Kubernetes Secret volume mounts use symlinks, prefer `extraEnv` (`env:KUROKEEP_CONN_*`) or non-symlinked mounts for connection files.
- `config.extraToml`: optional raw TOML snippet inserted at root scope before `[oidc]` for additional top-level keys (such as `experimental_sqlserver = true`) or extra `[[origins]]`
- `config.telemetry.*`: optional OpenTelemetry GenAI (`[telemetry]`) OTLP/HTTP JSON exporter settings (`endpoint`, `serviceName`, `sampleRatio`, `respectParentSampling`, `exportIntervalSecs`, `exportTimeoutSecs`, `maxQueueSize`, `maxBatchSize`, `allowPrivateEndpoint`, `headers`, `resourceAttributes`)
- `config.oidc.groupsClaim`: optional JWT/userinfo claim name for pre-created group membership sync
- `config.limits.modelMonthlyCostMicros`: optional global monthly USD microdollar ceiling across all apps
- `config.origins[]`: host bindings (`management`, `app`, `preview`) with optional `login: true|false` on app origins
- `networkPolicy.ingressFrom` / `networkPolicy.egress443Except` / `networkPolicy.extraEgress`: optional ingress peer restrictions, CIDR exclusions from TCP `443` egress (such as `169.254.169.254/32`), and extra egress rules

## Telemetry and NetworkPolicy example

To export OTLP/HTTP JSON spans and metrics to an in-cluster collector on TCP `4318`, configure `config.telemetry` alongside `networkPolicy.extraEgress`:

```yaml
extraEnv:
  - name: OTEL_AUTH_TOKEN
    valueFrom:
      secretKeyRef:
        name: otel-collector-auth
        key: token

config:
  telemetry:
    endpoint: "https://otel-collector.monitoring.svc.cluster.local:4318"
    serviceName: "kurokeep"
    sampleRatio: 1.0
    respectParentSampling: false
    headers:
      authorization: "env:OTEL_AUTH_TOKEN"
    resourceAttributes:
      deployment.environment.name: "production"

networkPolicy:
  egress443Except:
    - 169.254.169.254/32
  extraEgress:
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: monitoring
      ports:
        - protocol: TCP
          port: 4318
```

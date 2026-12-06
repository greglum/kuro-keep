# Kurokeep Helm Chart

Single-replica Helm chart for Kurokeep with NetworkPolicy isolation, read-only root filesystem, optional bundled PostgreSQL + `pgvector` StatefulSet, and core runtime config rendering plus `config.extraToml` for additional TOML settings.

## Prerequisites

1. Create the secret named by `existingSecret` (default `kurokeep-secrets`) containing:
   - `control_db_url`: PostgreSQL connection string for `mw_control` (defaults to host `postgres:5432` when `postgres.enabled` is `true` for in-place upgrade compatibility; if overriding `postgres.serviceName` at initial install for multi-release namespaces, point at `<postgres.serviceName>:5432` instead, note Kubernetes keeps `StatefulSet.spec.serviceName` immutable after creation; use `sslmode=disable` inside the isolated NetworkPolicy or external `sslmode=verify-full`)
   - `oidc_client_secret`: OIDC confidential client secret
2. If `postgres.enabled` is `true`, create the secret named by `postgres.existingSecret` (default `postgres-secrets`) containing `postgres_password`, `control_db_url`, and `sql_reader_url`.
3. If `postgres.enabled` is `false` while `networkPolicy.enabled` stays `true`, the default NetworkPolicy permits TCP `5432` egress only to in-namespace pods matching `app.kubernetes.io/name: postgres`. Add an egress rule via `networkPolicy.extraEgress` allowing TCP `5432` to your external PostgreSQL host (or set `networkPolicy.enabled: false` if your cluster manages policies elsewhere).
4. **SQL and vector `database_url` secret symlinks**: Kubernetes stores each Secret key as a symlink, and Kurokeep opens resource `database_url` files without following symlinks. Do not point SQL or vector resources at `file:/run/secrets/...`. The app pod no longer mounts `sql_reader_url` (only `postgres-secrets` needs it). Instead, inject `KUROKEEP_<NAME>` through `extraEnv` with `valueFrom.secretKeyRef` and reference `env:KUROKEEP_<NAME>` in the resource configuration (`MW_<NAME>` remains accepted as a legacy alias).

## Installing

```bash
helm install kurokeep oci://ghcr.io/greglum/charts/kurokeep \
  --version 0.5.0 \
  --set config.oidc.issuer=https://issuer.example.com \
  --set config.oidc.clientId=kurokeep-app
```

Install chart version 0.5.0 once the release workflow publishes it. For a checkout build, point Helm at the local chart directory and set the image reference explicitly.

For production deployments, set `image.digest` to a verified `sha256:...` digest from the release workflow instead of relying on floating tags.

If your `config.extraToml` read `file:/run/secrets/sql_reader_url`, switch it to `env:KUROKEEP_<NAME>` before upgrading, because that file is no longer mounted.

Run `make check-kubernetes` from a checkout to validate the chart and the kustomization with no cluster. `kubeconform` downloads its schemas, so it needs network access.

## Upgrading from the KuroGate 0.4 chart

Keep the existing release name and namespace. Back up the control database and artifacts before upgrading. If you use the bundled PostgreSQL, take a verified PostgreSQL backup and record the StatefulSet and its claims.

Start from the values used by the existing release. Set `nameOverride` to the previous chart name `kurogate` if it was empty, or keep the old override. Preserve any `fullnameOverride`, both existing secret names (previous defaults `kurogate-secrets` and `postgres-secrets`) and persistence settings. Set `postgres.serviceName` to the name in the installed StatefulSet. The published 0.4.0 chart always sets it to `postgres` even if its values specify another name. Set `image.repository` and `image.digest` to the signed Kurokeep image. Keep the artifact claim under the same ownership. Changing a chart-managed claim to `existingClaim` may cause Helm to remove it on upgrade.

Render the new chart using those values and compare it with the installed manifest before running `helm upgrade`. Confirm the Deployment and StatefulSet names, selectors, PostgreSQL service name, secret references, and claim names match. If any storage or selector identity must change, use a new release and restore the backups before switching traffic.

Provision the new variable names in the upgraded deployment. Update saved connection and MCP
upstream secret references from `env:KUROGATE_CONN_*` to `env:KUROKEEP_CONN_*` and SQL and
vector database references from `env:KUROGATE_*` to `env:KUROKEEP_*` before resuming client
traffic. The new resource validators reject the retired prefixes.

Before switching clients, replace the `kurogate` prompt body field with `kurokeep`, the
`x-kurogate-prompt` header with `x-kurokeep-prompt`, and `kurogate://` MCP resource URIs
with `kurokeep://`. Legacy `kgk_` API keys stop authenticating after the upgrade. If
upgrading directly from v0.4.0, issue `kkp_` keys after the new chart is running.

## Preview ingress

If you use previews, configure wildcard routing before upgrading. Keep the base preview host,
such as `preview.example.test`, in `config.origins` with kind `preview`. Minted previews open on
individual subdomains. Reserve `*.preview.example.test` for previews and point its wildcard DNS
record at the ingress controller. Add the quoted wildcard to `ingress.hosts` with path `/` and
include it in `ingress.tls` with a Secret containing a trusted wildcard certificate. If you use
an external ingress, route the same wildcard to the Kurokeep Service and forward the original
Host header.

Start from the chart's [preview ingress example](examples/preview-ingress.values.yaml).
`make helm-lint` renders it and checks that the wildcard route and TLS host match the configured
preview origin and that the wildcard has a TLS Secret. Copy its `ingress` block into your values and replace the example hosts and Secret
names. Keep every host you already serve, because Helm replaces lists. Then render your values from
a checkout to check the rules and TLS hosts before upgrading:

```bash
helm template kurokeep deploy/helm/kurokeep \
  --show-only templates/ingress.yaml \
  -f your-values.yaml
```

## Key values

- `serviceAccount.create` / `serviceAccount.name` / `serviceAccount.automountServiceAccountToken`
- `extraVolumes` / `extraVolumeMounts`: extra Pod volumes and container mounts
- `nodeSelector` / `tolerations` / `affinity` / `topologySpreadConstraints`: Pod scheduling constraints
- `config.connectionSecretsDir`: optional directory for `file:` connection credentials. Because `/etc/middleware` is mounted from the ConfigMap, mount a separate directory outside `/etc/middleware` (for example `/run/connections`) via `extraVolumes` and `extraVolumeMounts`. Since Kubernetes Secret volume mounts use symlinks, prefer `extraEnv` (`env:KUROKEEP_CONN_*`) or non-symlinked mounts for connection files.
- `config.extraToml`: optional raw TOML snippet inserted at root scope before `[oidc]` for additional top-level keys (such as `experimental_sqlserver = true`) or extra `[[origins]]`
- `config.telemetry.*`: optional OpenTelemetry GenAI (`[telemetry]`) OTLP/HTTP JSON exporter settings (`endpoint`, `serviceName`, `sampleRatio`, `respectParentSampling`, `exportIntervalSecs`, `exportTimeoutSecs`, `maxQueueSize`, `maxBatchSize`, `allowPrivateEndpoint`, `headers`, `resourceAttributes`)
- `config.oidc.groupsClaim`: optional JWT/userinfo claim name for pre-created group membership sync
- `config.limits.requestBodyBytes`, `modelMaxInputChars`, `modelMaxOutputTokens`, and `modelMaxItems`: set request and model bounds for your coding agent.
- `config.limits.modelMonthlyCostMicros`: optional global monthly USD microdollar ceiling across all apps
- `config.origins[]`: host bindings (`management`, `app`, `preview`) with optional `login: true|false` on app origins
- `config.probeHost`: optional Host header override for the HTTP probes. The default uses the management origin.
- `config.trustedProxies`: trust forwarded addresses only from the ingress controller CIDRs. Set `networkPolicy.ingressFrom` to restrict gateway traffic to those controllers.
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
    allowPrivateEndpoint: true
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

# Single-replica Kubernetes packaging

Portable packaging (`deploy/kustomization.yaml` and Helm chart at `deploy/helm/kurokeep/`),
validated without a cluster. One Kurokeep replica (`Recreate`, so two pods never share the artifacts
volume), one PostgreSQL StatefulSet, private by NetworkPolicy. TLS and hostnames belong to the
cluster's ingress, which must forward `Host` and set `X-Forwarded-For`; set `trusted_proxies`
in the ConfigMap to the ingress pod CIDR.

Before applying:

1. Create the namespace, then the secrets (values never live in these files):
   ```
   kubectl apply -f deploy/kubernetes/namespace.yaml
   kubectl -n middleware create secret generic middleware-secrets \
     --from-file=control_db_url --from-file=oidc_client_secret
   kubectl -n middleware create secret generic postgres-secrets --from-file=postgres_password \
     --from-file=control_db_url --from-file=sql_reader_url
   ```
2. Edit `configmap.yaml`: the hosts and public URLs, the `[oidc]` issuer and `client_id` (it ships
   as `REPLACE-with-client-id`, and nothing here refuses it), and a `bootstrap_operators` entry for
   the first operator. Set the startup, liveness, and readiness Host headers in `middleware.yaml`
   to the configured management host. Scope gateway ingress in `networkpolicy.yaml` to your
   ingress controller and add only its source CIDRs to `trusted_proxies`. Set the image digest in `deploy/kustomization.yaml` (`images[0].digest`).
3. SQL and vector resources: Kubernetes stores each secret key as a symlink, and resource
   `database_url` files are opened without following symlinks. The app pod does not mount
   `sql_reader_url`; only `postgres-secrets` needs it. Add an `env` entry to
   `middleware.yaml` named `KUROKEEP_<NAME>`, set from `middleware-secrets` with `secretKeyRef`, and
   point the resource at `env:KUROKEEP_<NAME>`, not at `file:/run/secrets/sql_reader_url` (`MW_<NAME>`
   remains accepted as a legacy alias).
4. `kubectl apply -k deploy`

Upgrade note: if a custom config read `file:/run/secrets/sql_reader_url`, switch it to the
`env:KUROKEEP_<NAME>` form from step 3 before applying, because that file is no longer mounted.

Validate with no cluster by running `make check-kubernetes` from the repository root. `kubeconform` downloads its schemas, so it needs network access.

If you use previews, configure wildcard routing before upgrading. Keep the base preview host,
such as `preview.example.test`, as the preview origin in the ConfigMap. Reserve
`*.preview.example.test` for previews. Point its wildcard DNS record at the ingress controller,
route the wildcard to the middleware Service with the original Host header, and configure a
trusted wildcard certificate for it. Minted previews open on those subdomains. This kustomization
includes no Ingress. The checked [Helm example](../helm/kurokeep/examples/preview-ingress.values.yaml) shows the route
and TLS entries your external ingress needs.

The kustomization sits in `deploy/` so its ConfigMap generator reads the same
`deploy/postgres/initdb/10-roles.sh` that Compose mounts.

# Single-replica Kubernetes packaging

Portable packaging, validated offline; no production cluster runs it. One middleware replica
(`Recreate`, so two pods never share the artifacts volume), one PostgreSQL StatefulSet, private by
NetworkPolicy. TLS and hostnames belong to the cluster's ingress, which must forward `Host` and set
`X-Forwarded-For`/`X-Forwarded-Proto`; set `trusted_proxies` in the ConfigMap to the ingress pod
CIDR.

Before applying:

1. Create the secrets (values never live in these files):
   ```
   kubectl -n middleware create secret generic middleware-secrets \
     --from-file=control_db_url --from-file=sql_reader_url --from-file=oidc_client_secret
   kubectl -n middleware create secret generic postgres-secrets --from-file=postgres_password \
     --from-file=control_db_url --from-file=sql_reader_url
   ```
   Kubernetes secret volumes store each key as a symlink, and resource `database_url` files are
   opened without following symlinks. So point SQL and vector resources at an `env:MW_*`
   variable (for example `env:MW_SQL_READER_URL` set from `middleware-secrets` with
   `secretKeyRef`), not at `file:/run/secrets/sql_reader_url`.
2. Set the image digest in `deploy/kustomization.yaml` (`images[0].digest`) and the hosts in
   `configmap.yaml`.
3. `kubectl apply -k deploy`

The kustomization sits in `deploy/` so its ConfigMap generator reads the same
`postgres/initdb/10-roles.sh` that Compose mounts.

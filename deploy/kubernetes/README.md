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

## Optional: host-vended Bedrock credentials

Use this only when a Bedrock model or Knowledge Base connection needs AWS credentials that a job on
the node writes to files. The default manifests do not include it, and Kurokeep does not get or
renew the credentials. Live cluster binding and credential rotation have not been verified.

Follow the numbered steps and warnings in the
[Helm values example](../helm/kurokeep/examples/bedrock-host-credentials.values.yaml) for the node
directory and the `config` file. In short:

- Let only root write. Anyone who can write `config`, or replace the directory, can run commands
  in the container. Use `root:10001`, mode `0750` for `/run/kurokeep-aws` and `0440` for `config`
  and `bedrock.json`. Scope the credentials to the Bedrock actions and resources you use.
- Write both files before the Pod starts. Restart the Deployment after changing `config`. After a
  reboot empties tmpfs, restore the files and restart. Do not delete, recreate or remount the
  directory while the Pod runs.
- Rotate early, with more than five minutes left and `Expiration` always set. Write a temporary
  file in the same directory, set its owner and mode, then rename it over `bedrock.json`.

A cluster administrator first creates a volume and a claim. The shipped namespace enforces Pod
Security `restricted`, which refuses a hostPath volume in a Pod but allows a claim, so leave the
namespace labels as they are. This still exposes a node directory, so review it as such. Set the
affinity value to the node's `kubernetes.io/hostname` label, which can differ from the node name, save this outside the kustomization and apply it with `kubectl apply -f`:

```yaml
apiVersion: v1
kind: PersistentVolume
metadata:
  name: kurokeep-aws-credentials
spec:
  capacity:
    storage: 1Mi
  accessModes: [ReadWriteOnce]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  claimRef:
    namespace: middleware
    name: kurokeep-aws-credentials
  local:
    path: /run/kurokeep-aws
  nodeAffinity:
    required:
      nodeSelectorTerms:
        - matchExpressions:
            - key: kubernetes.io/hostname
              operator: In
              values: [REPLACE-with-hostname-label]
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: kurokeep-aws-credentials
  namespace: middleware
spec:
  accessModes: [ReadWriteOnce]
  storageClassName: ""
  volumeName: kurokeep-aws-credentials
  resources:
    requests:
      storage: 1Mi
```

`nodeAffinity` pins the Pod to that node, so the artifacts volume must be able to attach there too.
Then add this patch to `deploy/kustomization.yaml`. It changes only the `middleware` container and
its Pod volumes, not PostgreSQL, the NetworkPolicy or the service account token setting:

```yaml
patches:
  - patch: |-
      apiVersion: apps/v1
      kind: Deployment
      metadata:
        name: middleware
      spec:
        template:
          spec:
            containers:
              - name: middleware
                env:
                  - name: AWS_CONFIG_FILE
                    value: /run/kurokeep-aws/config
                  - name: AWS_EC2_METADATA_DISABLED
                    value: "true"
                volumeMounts:
                  - name: aws-credentials
                    mountPath: /run/kurokeep-aws
                    readOnly: true
            volumes:
              - name: aws-credentials
                persistentVolumeClaim:
                  claimName: kurokeep-aws-credentials
                  readOnly: true
```

Keep both `readOnly: true` lines. Without the one on the claim, the kubelet can apply `fsGroup` to
the local volume and change the group and modes you set. Check them on the node after the Pod
starts. Mount the whole directory, never one file or a `subPath`, or renamed files will not reach
the container. Keep your cluster's block on Pod access to node metadata:
`AWS_EC2_METADATA_DISABLED` only stops the SDK from trying it.

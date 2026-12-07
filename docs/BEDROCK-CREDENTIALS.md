# Host-vended AWS credentials for Bedrock

Use this setup when containers cannot reach the instance metadata service (`metadata_guard` with
hop limit 1) and a Bedrock model or Bedrock Knowledge Base connection needs AWS credentials. The
host obtains short-lived credentials and writes them to files. Kurokeep reads them through the AWS
SDK's `credential_process` setting. Kurokeep ships the reading side only: the host job that obtains
and renews the credentials belongs to your deployment.

## Compose settings (`deploy/compose.yaml`)

Set these optional variables in `site.env` (`deploy/site.env.example`). They carry a `KUROKEEP_`
prefix because the host update service also loads `site.env`, and the host AWS CLI must keep using
the instance role. Compose passes them into the container as `AWS_CONFIG_FILE` and
`AWS_EC2_METADATA_DISABLED`:

| Setting | Default | Value for this setup |
| --- | --- | --- |
| `KUROKEEP_AWS_CREDENTIALS_DIR` | `./aws` in the project directory | A host directory, ideally on tmpfs, such as `/run/kurokeep-aws`. Mounted read-only at `/etc/middleware/aws`. |
| `KUROKEEP_AWS_CONFIG_FILE` | `/etc/middleware/aws/config` | Keep the default. It is a path inside the container. |
| `KUROKEEP_AWS_EC2_METADATA_DISABLED` | `false` | `true`, so the SDK does not try the blocked metadata service. |

For Helm deployments, see `deploy/helm/kurokeep/examples/bedrock-host-credentials.values.yaml`.

## Files in the credentials directory

The `config` file names the command. Both `/bin/cat` and `/bin/sh` (used by the SDK) are in the
runtime image:

```ini
[default]
region = us-west-2
credential_process = /bin/cat /etc/middleware/aws/bedrock.json
```

The `bedrock.json` file holds the SDK's process credential output (values below are placeholders):

```json
{
  "Version": 1,
  "AccessKeyId": "<access key id>",
  "SecretAccessKey": "<secret access key>",
  "SessionToken": "<session token>",
  "Expiration": "2030-01-01T00:00:00Z"
}
```

## Host rules

- **Always set `Expiration`.** Without it, Bedrock Knowledge Base search keeps the first
  credentials until restart.
- **Renew early.** Replace the file well before it expires, always with more than five minutes
  left. Write a temporary file in the same directory, set its owner and mode, then rename it over
  `bedrock.json`. Kurokeep runs the command again when it needs new credentials, so renewal needs
  no restart.
- **Write `config` before Kurokeep starts.** The SDK parses it once, at first use, and keeps the
  result, including "no profile found". Restart Kurokeep after adding or changing it. After a
  reboot, a tmpfs directory is empty, so populate it before the stack starts.
- **Let only root write.** The SDK runs the `credential_process` line as a shell command inside the
  container, so anyone who can write `config` can run commands there. Give the directory
  `root:10001` mode `0750`, and both files `root:10001` mode `0440` (the container runs as uid and
  gid 10001).
- **Scope the role.** One set of credentials serves every Bedrock model and Knowledge Base
  connection. Allow only the model and Knowledge Base actions and resources you use, not the host
  role's other permissions.

The AWS default chain still applies: credentials in environment variables come first, then this
profile. If the command fails, the request fails; the SDK does not fall back to instance metadata.
With this profile, getting credentials makes no network call from the container.

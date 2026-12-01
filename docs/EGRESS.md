# Egress policy

Which addresses the middleware may connect to on an operator's behalf. Requests never choose a
destination: model and search connections and SQL databases are operator-set. Search connections
(Qdrant, OpenSearch, Elasticsearch, Chroma, Weaviate, Milvus, Pinecone, Redis) follow the model
connection rules below, checked on save and again before each search, with the same pinned
resolver. Redis is not HTTP: its `rediss://` and `redis://` URLs are checked as `https` and `http`,
and its connection (`search/resp.rs`) resolves the host itself, checks every address with the same
rule and connects only to a checked address. MongoDB is deferred because its driver resolves
hosts itself and cannot be held to these rules. Managed retrieval connections (Azure AI Search,
Bedrock Knowledge Bases, Vertex AI Search) follow the same rules through the same pinned client.
Upstream MCP discovery follows the same rules through the same pinned client, checked on save and
again before each discovery.
Bedrock Knowledge Bases always counts as sending a credential; Azure AI Search and Vertex AI
Search do when their auth kind is not `none`. A `bedrock_kb` `base_url` may only name Bedrock's
own hosts ([SEARCH-MANAGED.md](SEARCH-MANAGED.md), "Bedrock endpoints"). One
exception, the same one the Bedrock model adapter already has: `aws-config` finds AWS
credentials with its default chain, and may read the host role from the instance metadata service
with its own client, outside this policy. That is the only path to a metadata address; apps and
connections still cannot reach it. On the production host the metadata guard blocks it
([OPERATIONS.md](OPERATIONS.md)), so Bedrock there needs
[host-vended credentials](#host-vended-aws-credentials).
Redis also refuses an IP host not written as a plain literal (`127.0.0.1.`, `0x7f.1`), which
would pass the address check and then be resolved as a name. Code: `crates/resources/src/egress.rs`
(model connections) and `crates/resources/src/sql/host.rs` (SQL databases).

## Model connections

Connection endpoints must use `https` unless `allow_private_network` is set, and a connection that
sends a credential (auth kind not `none`) needs `https` whatever that flag says, except to a
loopback IP literal (`127.0.0.0/8`, `::1`). Link-local
(`169.254.0.0/16`, `fe80::/10`, which hold the metadata service), `fd00:ec2::254`, unspecified
(`0.0.0.0/8`, `::`), multicast, broadcast and reserved addresses are always refused, as are the
IPv6 transition and deprecated ranges 6to4 (`2002::/16`), Teredo (`2001::/32`), IPv4-compatible
(`::/96`), SIIT (`::ffff:0:0:0/96`), local-use NAT64 (`64:ff9b:1::/48`) and site-local
(`fec0::/10`). Private, loopback and shared ranges (`10/8`, `172.16/12`, `192.168/16`, `127/8`,
`100.64/10`, `::1`, `fc00::/7`) are refused unless `allow_private_network`. IPv4-mapped and
well-known NAT64 (`64:ff9b::/96`) addresses are checked
as IPv4. IP literals are checked when saved. Hostnames resolve through a resolver that checks
every address and refuses the whole answer if any fails; the connector connects only to the
checked addresses, so DNS rebinding cannot reach a refused one. Redirects, retries and
environment proxies are off. The inline `http_fixture` provider's endpoint passes the same checks
as a private network: local hosts are allowed, link-local and metadata addresses never are; it also
needs `dev_fixture_providers` in the server config.

## SQL databases

Databases usually live on private networks, so a SQL or vector resource may reach private and
loopback addresses without a flag. Link-local (the metadata service), `fd00:ec2::254`, unspecified,
multicast, broadcast, reserved and the IPv6 transition ranges above are refused for every engine.
PostgreSQL, MySQL and vector (pgvector) resources: the host in the parsed connection options is
checked when the pool for a revision is built (an IP literal directly, a name by resolving it with a
2 s limit; any refused address, or a failed lookup, refuses the pool with `503 unavailable`, "The
database address is not allowed."). sqlx resolves the name again when it connects, so an answer that
changes after the check is not seen; the URL is an operator-set secret, never request input. A Unix
socket is not a network address and is allowed. SQL Server: every new connection resolves the host
itself, checks every address and opens the socket to a checked one, so the checked address is the
one used; an Azure SQL redirect is followed once and checked the same way. Details:
[SQL.md](SQL.md).

## Host-vended AWS credentials

Use this when containers cannot reach the instance metadata service but a Bedrock model or Bedrock
Knowledge Base connection needs AWS credentials. The host gets short-lived credentials and writes
them to files. Kurokeep reads them through the AWS SDK's `credential_process` setting. Keep the
metadata guard and the hop limit of 1. Kurokeep ships the reading side only: the host job that
gets and renews the credentials belongs to your deployment.

Host settings for `deploy/compose.yaml`, set in `site.env`. All are optional. They carry a
`KUROKEEP_` prefix because the host update service also loads `site.env`, and the host AWS CLI must
keep using the instance role. Compose passes them into the container as `AWS_CONFIG_FILE` and
`AWS_EC2_METADATA_DISABLED`:

| Setting | Default | Value for this setup |
| --- | --- | --- |
| `KUROKEEP_AWS_CREDENTIALS_DIR` | `./aws` in the project directory | A host directory, ideally on tmpfs, such as `/run/kurokeep-aws`. It is mounted read-only at `/etc/middleware/aws`. |
| `KUROKEEP_AWS_CONFIG_FILE` | `/etc/middleware/aws/config` | Keep the default. It is a path inside the container. |
| `KUROKEEP_AWS_EC2_METADATA_DISABLED` | `false` | `true`, so the SDK does not try the blocked metadata service. |

The directory holds two files. The `config` file names the command. Both `/bin/cat` and the
`/bin/sh` that the SDK uses to run it are in the runtime image:

```ini
[default]
region = us-west-2
credential_process = /bin/cat /etc/middleware/aws/bedrock.json
```

The `bedrock.json` file is the SDK's process credential output. Values here are placeholders:

```json
{
  "Version": 1,
  "AccessKeyId": "<access key id>",
  "SecretAccessKey": "<secret access key>",
  "SessionToken": "<session token>",
  "Expiration": "2030-01-01T00:00:00Z"
}
```

Rules for the host:

- **Always set `Expiration`.** Without it, Bedrock Knowledge Base search keeps the first
  credentials until restart.
- **Renew early.** Replace the file well before it expires, always with more than five minutes
  left. Write a temporary file in the same directory, set its owner and mode, then rename it over
  `bedrock.json`. Kurokeep runs the command again when it needs new credentials, so renewal needs
  no restart.
- **Write `config` before Kurokeep starts.** The SDK parses it once, at first use, and keeps the
  result, including "no profile found". Restart Kurokeep after adding or changing it. After a
  reboot, a tmpfs directory is empty, so fill it before the stack starts.
- **Let only root write.** The SDK runs the `credential_process` line as a shell command inside the
  container, so anyone who can write `config` can run commands there. Give the directory
  `root:10001` mode `0750`, and both files `root:10001` mode `0440` (the container runs as uid and
  gid 10001).
- **Scope the role.** One set of credentials serves every Bedrock model and Knowledge Base
  connection. Allow only the model and Knowledge Base actions and resources you use, not the host
  role's other permissions.

The AWS default chain still applies: credentials in environment variables come first, then this
profile. If the command fails, the request fails; the SDK does not move on to instance metadata.
With this profile, getting credentials makes no network call from the container.

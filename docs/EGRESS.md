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
Bedrock Knowledge Bases always counts as sending a credential, so it needs `https` off loopback IP
literals; Azure AI Search and Vertex AI Search count as sending one when their auth kind is not
`none` (with `auth: none` and no preset they may use `http` like any other connection); Bedrock's
endpoint is the region's `bedrock-agent-runtime` host unless the connection sets `base_url`, which
may only name that host, its `-fips` twin or its interface VPC endpoint (or, with
`dev_fixture_providers`, a loopback literal), since it receives the role's signed session token. One
exception, the same one the Bedrock model adapter already has: the host role's AWS credentials
are read by `aws-config` from the instance metadata service with its own client, outside this
policy. That is the only path to a metadata address; apps and connections still cannot reach it.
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

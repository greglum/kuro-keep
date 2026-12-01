# Upstream MCP registrations (inert)

Operators can register external Streamable HTTP MCP servers on the management origin, under Console -> **Resources -> MCP upstreams** or with the routes below. Registrations are inert: managing them makes no DNS lookup and no outbound connection, and `POST /mcp` exposes no upstream tools. Only the discovery action below contacts an upstream. In the Console it is the **Discover tools** button on each row. Grants and proxied execution are not implemented yet.

| Route | Purpose |
| --- | --- |
| `GET /api/v1/admin/mcp-upstreams` | List by `id` (`limit`, `cursor`) answering `{items, next_cursor}` |
| `POST /api/v1/admin/mcp-upstreams` | Register (`201`): `id`, `display_name`, `endpoint_url`, `auth` (default `none`), `allow_private_network` (default false), `enabled` (false only) |
| `PATCH /api/v1/admin/mcp-upstreams/{id}` | Change any field except `id`. An empty patch is `422` |
| `DELETE /api/v1/admin/mcp-upstreams/{id}` | Remove: `200 {"deleted": true, "id": "..."}` |
| `POST /api/v1/admin/mcp-upstreams/{id}/discover` | List the upstream's tools once: `{id, protocol_version, pages, tools}` |

- **Fail closed**: `enabled: true` is refused with `422 validation_failed` at `/enabled` on `POST` and `PATCH`, and a database check keeps every row disabled.
- **Auth**: `{kind: none}` or `{kind: bearer, secret}`. Other kinds and any `header` are refused. `secret` is a reference under the connection scope (`env:KUROKEEP_CONN_*` or a file inside `connection_secrets_dir`, see [CONNECTIONS.md](CONNECTIONS.md)) and reads back only as `{ref, set}`.
- **Endpoint**: follows the model connection rules in [EGRESS.md](EGRESS.md), with at most 2048 bytes and no whitespace or control characters. A change to `endpoint_url`, `auth`, or `allow_private_network` checks all three together. To move an upstream to another endpoint with a new credential, save a new `secret` reference in the same `PATCH`. If you replace the contents behind the old reference first, a discovery can send the new credential to the old endpoint.
- **Audit**: `mcp_upstream.create`, `mcp_upstream.update`, and `mcp_upstream.delete`, including refused attempts. The detail never carries the auth block.
- **Discovery**: checks the stored row again, reads the credential, confirms the row is unchanged (`409` if not), then sends `initialize` and `tools/list` to that URL over the pinned client, with no redirects. It offers MCP `2025-11-25` and accepts `2025-06-18` and `2025-03-26`. Nothing is stored or exposed. Tool text is untrusted.
- **Discovery in the Console**: the list never discovers on its own. Each click on **Discover tools** asks for one discovery, and the button does nothing while one is running. The Console shows the protocol version, the tool count, and each tool's name and description as plain text, not input schemas. It keeps the answer only on the open page and shows it only while the list still holds that record unchanged.
- **Discovery limits**: two at once (`503 overloaded`, not audited), 10 seconds (or `model_timeout_secs` if lower), 1 MiB read, 20 pages, 200 tools; per tool a 128-byte visible ASCII name, 8 KiB description, and 64 KiB schema. Going over one of the upstream limits, a repeated or invalid cursor, or an answer repeating the credential fails the call with `502`. An event stream must end after its answer.
- **Discovery audit**: `mcp_upstream.discover_attempt` is written before anything is sent, so every outbound exchange has one. `mcp_upstream.discover` then records the outcome: counts, or a `code` and, where there is one, a fixed `reason`, never upstream text. A call that stops before the attempt is written, such as an unknown ID, can record only an outcome. The server waits up to five seconds for the outcome write to finish, and an attempt with no outcome record leaves the result unknown. A call refused as overloaded, or because the server is already shutting down, records neither.

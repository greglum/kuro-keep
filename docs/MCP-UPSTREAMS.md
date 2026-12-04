# Upstream MCP servers

Operators can register external Streamable HTTP MCP servers on the management origin, under Console -> **Resources -> MCP upstreams** or with the routes below, and serve their tools on `POST /mcp`. A tool reaches a caller only after four steps: an operator syncs the upstream's tools, which pins each definition by hash; approves the hash they reviewed; grants the tool to an app and to a person or group; and turns the upstream on. Kurokeep contacts an upstream only for discovery, sync, and a granted `tools/call`. There is no managed `stdio` transport.

## Registration

| Route | Purpose |
| --- | --- |
| `GET /api/v1/admin/mcp-upstreams` | List by `id` (`limit`, `cursor`) answering `{items, next_cursor}` |
| `POST /api/v1/admin/mcp-upstreams` | Register (`201`): `id`, `display_name`, `endpoint_url`, `auth` (default `none`), `allow_private_network` (default false), `enabled` (default false) |
| `PATCH /api/v1/admin/mcp-upstreams/{id}` | Change any field except `id`, `enabled` included. An empty patch is `422` |
| `DELETE /api/v1/admin/mcp-upstreams/{id}` | Remove: `200 {"deleted": true, "id": "..."}`. Its pinned tools and grants go with it |
| `POST /api/v1/admin/mcp-upstreams/{id}/discover` | List the upstream's tools once, as a preview: `{id, protocol_version, pages, tools}`. Nothing is stored |

- **Auth**: `{kind: none}` or `{kind: bearer, secret}`. Other kinds and any `header` are refused. `secret` is a reference under the connection scope (`env:KUROKEEP_CONN_*` or a file inside `connection_secrets_dir`, see [CONNECTIONS.md](CONNECTIONS.md)) and reads back only as `{ref, set}`. Kurokeep sends this credential to the upstream; it never forwards the caller's API key or session.
- **Endpoint**: follows the model connection rules in [EGRESS.md](EGRESS.md), with at most 2048 bytes and no whitespace or control characters. A change to `endpoint_url`, `auth`, or `allow_private_network` checks all three together. To move an upstream to another endpoint with a new credential, save a new `secret` reference in the same `PATCH`. If you replace the contents behind the old reference first, a discovery or call can send the new credential to the old endpoint.
- **Audit**: `mcp_upstream.create`, `mcp_upstream.update` (with `enabled` when it changed), and `mcp_upstream.delete`, including refused attempts. The detail never carries the auth block.

## Discovery and sync

| Route | Purpose |
| --- | --- |
| `POST /api/v1/admin/mcp-upstreams/{id}/tools/sync` | Discover, then pin the whole list: `{id, protocol_version, pages, sync: {added, changed, removed, unapproved}}` |
| `GET /api/v1/admin/mcp-upstreams/{id}/tools` | Pinned tools by name (`limit`, `cursor`): `{items, next_cursor}` |
| `PATCH /api/v1/admin/mcp-upstreams/{id}/tools/{tool}` | `{approved, expected_sha256?}`. The tool name is percent-encoded in the path |

- **Exchange**: discovery and sync check the stored row again, read the credential, confirm the row is unchanged (`409` if not), then send `initialize` and `tools/list` to that URL over the pinned client, with no redirects. They offer MCP `2025-11-25` and accept `2025-06-18` and `2025-03-26`. Tool text is untrusted.
- **Limits**: two at once (`503 overloaded`, not audited), 10 seconds (or `model_timeout_secs` if lower), 1 MiB read, 20 pages, 200 tools; per tool a 128-byte visible ASCII name, 1 KiB title, 8 KiB description, 64 KiB schema and 8 KiB annotations. Going over one of the upstream limits, a repeated or invalid cursor, or an answer repeating the credential fails the call with `502`. An event stream must end after its answer.
- **Audit**: `mcp_upstream.discover_attempt` is written before anything is sent, so every outbound exchange has one. `mcp_upstream.discover` or `mcp_upstream.tools_sync` then records the outcome: counts, or a `code` and, where there is one, a fixed `reason`, never upstream text. The server waits up to five seconds for the outcome write. A call refused as overloaded, or because the server is already shutting down, records neither.
- **Pinning**: a sync stores each tool's `title`, `description`, `inputSchema`, and `annotations` with `definition_sha256`, the SHA-256 of the canonical JSON of `{name, title, description, inputSchema, annotations}` (keys sorted). It writes only after a complete discovery, in one transaction, and only while the registration is the one it read (`409` otherwise). A tool the upstream no longer lists is marked `removed_upstream` and loses its approval.
- **Rug-pull defense**: an approval holds for one hash. When a sync stores a different definition for an approved tool, the approval is cleared at once and the tool stops being served. The list shows it as `drifted: true` until it is approved again.
- **Approval**: approving needs `expected_sha256`, the hash the operator reviewed. It is `409` if the stored definition has another hash, and `422` for a tool the upstream no longer lists. Revoking needs no hash. Audited as `mcp_upstream_tool.approve` and `mcp_upstream_tool.revoke`, refusals included.
- **Console**: the list never discovers on its own. **Discover tools** shows the upstream's live list on the open page only. **Tools** opens a panel with **Turn on** or **Turn off**, **Sync tools**, each pinned tool with its state (approved, not approved, changed since approval, removed upstream) and short hash, **Approve** (which sends the hash shown) and **Revoke**, and the tool grants. Tool text renders as plain text.

## Grants

| Route | Purpose |
| --- | --- |
| `GET /api/v1/admin/mcp-upstreams/{id}/grants` | `{app_grants, user_grants, group_grants}` on this upstream's tools |
| `POST /api/v1/admin/mcp-upstreams/{id}/grants` | `{kind: app, user or group, target_id, tool_name}`: `201` when added, `200` with `changed: 0` when it existed, `404` for an unknown tool or target |
| `DELETE /api/v1/admin/mcp-upstreams/{id}/grants` | Same JSON body: `200` with `changed` |

A principal's `target_id` is its UUID; apps and groups use their ids. Grants are audited as `mcp_tool_grant.create` and `mcp_tool_grant.delete`. Resource grants (`/api/v1/admin/grants`) refuse the `mcp.call` operation, and `authorize` never matches it to a resource.

## Calls on `/mcp`

A key needs the `mcp.call` scope (`POST /api/v1/admin/api-keys`, not in the default scopes). `tools/list` then adds each tool where the upstream is on, the tool is approved for the hash it has now and still listed upstream, the key's app is enabled and the caller can open it, and both an app grant and a user or group grant name that tool. It is named `upstream__<upstream_id>__<tool_name>` and carries the pinned `description`, `inputSchema`, and `annotations`, never live upstream text. A name in `tools/call` is matched whole against that form in one SQL statement, never split on `__`.

A `tools/call` passes three gates:

1. **Authorization and input**: the scope and the statement above, then the arguments against the pinned `inputSchema` (`type`, `required`, `properties`, `additionalProperties`, `enum`, `const`, `minLength`, `maxLength`, `minimum`, `maximum`, `items`, `minItems`, `maxItems`; depth 32; other keywords are left to the upstream). Then input guardrails: an active lock refuses, a block refuses, and a redaction changes what is sent, which must still fit the schema.
2. **Dispatch**: one of eight places for upstream calls in this process (`overloaded` tool error otherwise), the stored registration validated again, its credential read, the authorization and pin checked again against the same definition and registration, then `initialize` and `tools/call` over the pinned client, bounded by 30 seconds (or `model_timeout_secs`) and 1 MiB.
3. **Output**: only `text` content and an object `structuredContent` are passed on (`unsupported_content` otherwise). Output guardrails run over the whole result and may redact or block it (`content_filter`). An answer repeating the credential, an upstream JSON-RPC error, or a protocol failure is an `upstream_failed` tool error with a fixed reason; upstream error text is never passed on.

An unknown name, a missing scope, and a tool the key may not call all answer JSON-RPC `-32602 Unknown MCP tool.`, so names cannot be probed. Arguments outside the schema are `-32602` with the failing place; a caller without access to the app, or locked by a guardrail, gets `-32002`. Each dispatched call leaves a `resource_requests` row (`operation` `mcp.call`, `resource_id` `mcp:<upstream_id>`), an `execute_tool` span, process metrics, and an `mcp_upstream_tool.call` audit event with the upstream id, tool name, `definition_sha256`, outcome, and duration. None of them holds arguments or results.

## Recovery

A restore keeps upstreams that live turned off or denied private networks off, revokes approvals live does not hold for the same hash, and removes tool grants live no longer has ([RECOVERY.md](RECOVERY.md)). Backups from before migrations 2023 and 2024 still reconcile.

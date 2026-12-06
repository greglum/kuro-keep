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
- **New endpoint**: a `PATCH` that changes `endpoint_url` clears the approval of every pinned tool of that upstream in the same transaction, even for definitions with the same hash: another endpoint may be another server. It also marks every stored tool `removed_upstream`, so nothing can be approved until a sync reads the definitions from the new endpoint. Sync and approve again.
- **Audit**: `mcp_upstream.create`, `mcp_upstream.update` (with `enabled` when it changed, and `endpoint_url` with `unapproved` when it changed), and `mcp_upstream.delete`, including refused attempts. The detail never carries the auth block.

## Discovery and sync

| Route | Purpose |
| --- | --- |
| `POST /api/v1/admin/mcp-upstreams/{id}/sync` | Discover, then pin the whole list: `{id, protocol_version, pages, sync: {added, changed, removed, unapproved}}`. It sits beside `discover`, so a tool named `sync` is approved at `.../tools/sync` like any other |
| `GET /api/v1/admin/mcp-upstreams/{id}/tools` | Pinned tools by name (`limit`, `cursor`): `{items, next_cursor}`. Each item includes lossless display text in `input_schema_json` and `annotations_json`, plus `schema_supported` and `schema_error` (`null` when supported): whether approval can check the `inputSchema`, and the first place it cannot |
| `PATCH /api/v1/admin/mcp-upstreams/{id}/tools/{tool}` | `{approved, expected_sha256?, expected_upstream_updated_at?}`. The tool name is percent-encoded in the path |
| `POST /api/v1/admin/mcp-upstreams/{id}/approve-tools` | `{expected_upstream_updated_at, tools: [{tool_name, expected_sha256}]}`: approve all the named tools, or none. `200 {approved}` with the count. It sits beside `sync`, so a tool named `approve-tools` is still addressed at `.../tools/approve-tools` |

- **Exchange**: discovery and sync check the stored row again, read the credential, confirm the row is unchanged (`409` if not), then talk to that URL over the pinned client, with no redirects. Tool text is untrusted.
- **Protocol version**: the first request is `server/discover` at MCP `2026-07-28`, with empty client capabilities in `_meta` and `MCP-Protocol-Version` and `Mcp-Method` headers that mirror the body. Kurokeep reads the answer before it falls back. The fallback follows the backward compatibility rules in the spec's Streamable HTTP transport ([basic/transports, backward compatibility](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports#backward-compatibility)) and the version compatibility matrix ([basic/versioning](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning#compatibility-matrix)). A JSON-RPC error counts only when it is well formed, with an integer `code` and a string `message`; "this request" means the error carries the probe's id.

  | Answer to `server/discover` | Next step |
  | --- | --- |
  | `200`, a result with `resultType` exactly `complete`, listing `2026-07-28` and a `tools` capability | Modern: `tools/list` with the same `_meta` and headers on every page. Any `Mcp-Session-Id` is ignored |
  | `200`, a result whose `resultType` is missing, `null`, or another value (such as `input_required`) | `502` (reason `incomplete`) |
  | `200`, a `-32601` error to this request (Kurokeep's own `/mcp`, for one) | Legacy handshake |
  | `200`, a `-32602` error to this request (the Python SDK in stateless JSON mode, for one) | Legacy handshake |
  | `400`, a body that is empty or not a modern JSON-RPC error | Legacy handshake |
  | `404`, a body that is empty, not JSON-RPC (an HTML page, say), or a `-32601` error to this request | Legacy handshake |
  | `404` with any other JSON-RPC answer | `502` |
  | `-32022` (unsupported version), at `200` or `400` | Legacy handshake offering the first of the three legacy revisions that `data.supported` lists, or `502` (reason `revision`) if it lists none |
  | `-32020` or `-32021`, at `200` or `400` | A modern upstream refused the request: `502` (reason `negotiation`), no fallback |
  | Any other status (`401`, `403`, `405`, `429`, `5xx`, a redirect), a transport or TLS failure, a timeout, or a malformed success | `502`, no fallback |

  The legacy handshake is one `initialize` offering `2025-11-25` and accepting `2025-06-18` or `2025-03-26`, the `initialized` notification, then `tools/list`. A legacy session id is kept in memory for this exchange only. On that path a `tools/list` result may leave out `resultType`, as older revisions do; if it is present it must be `complete`. On the modern path it must always be exactly `complete`, so an empty or partial list is never taken as the upstream's whole list.
  - `protocol_version` in the answer is the revision used. Proxied `tools/call` still uses the legacy handshake.
- **Limits**: two at once (`503 overloaded`, not audited), 10 seconds (or `model_timeout_secs` if lower) and 1 MiB read over the whole exchange, version probe and fallback included, 20 pages, 200 tools; per tool a 128-byte visible ASCII name, 1 KiB title, 8 KiB description, 64 KiB schema and 8 KiB annotations. Going over one of the upstream limits, a repeated or invalid cursor, or an answer repeating the credential fails the call with `502`. An event stream must end after its answer.
- **Audit**: `mcp_upstream.discover_attempt` is written before anything is sent, so every outbound exchange has one. `mcp_upstream.discover` or `mcp_upstream.tools_sync` then records the outcome: counts, or a `code` and, where there is one, a fixed `reason`, never upstream text. The server waits up to five seconds for the outcome write. A call refused as overloaded, or because the server is already shutting down, records neither.
- **Pinning**: a sync stores each tool's `title`, `description`, `inputSchema`, and `annotations` with `definition_sha256`, the SHA-256 of the canonical JSON of `{name, title, description, inputSchema, annotations}` (keys sorted). It writes only after a complete discovery, in one transaction, and only while the registration is the one it read (`409` otherwise). A tool the upstream no longer lists is marked `removed_upstream` and loses its approval.
- **Rug-pull defense**: an approval holds for one hash. When a sync stores a different definition for an approved tool, the approval is cleared at once and the tool stops being served. The list shows it as `drifted: true` until it is approved again.
- **Approval**: approving needs the reviewed tool hash (`expected_sha256`) and registration revision (`expected_upstream_updated_at`, returned as `upstream_updated_at` on the tool). It is `409` if either has changed, and `422` for a tool the upstream no longer lists or whose `inputSchema` cannot be checked in full (see gate 1 below). Revoking needs neither value. Audited as `mcp_upstream_tool.approve` and `mcp_upstream_tool.revoke`, refusals included.
- **Bulk approval**: 1 to 200 distinct tools in one transaction. Empty, too long, or repeated names are `422`. The registration revision is checked first (`404` unknown upstream, `409` changed), then each tool: `404` not pinned, `422` removed upstream or schema that cannot be checked, `409` changed hash. Any refusal approves nothing. Audited once as `mcp_upstream_tool.bulk_approve` on the upstream id, with the approved names and hashes, or the refusal `code`.
- **Console**: the list never discovers on its own. **Discover tools** shows the upstream's live list on the open page only. **Tools** opens a panel with **Turn on** or **Turn off**, **Sync tools**, each pinned tool with its state (approved, not approved, changed since approval, removed upstream), short hash and **Definition** (title, description, input schema, annotations, and full hash), **Approve** (which sends the reviewed hash and registration revision) and **Revoke**, and the tool grants. A tool whose schema cannot be checked is marked **Schema unsupported** with the reason and cannot be approved. Other unapproved tools have a checkbox; **Select all valid** and **Approve selected** use bulk approval. Grants are chosen from lists of apps, people, and groups. Tool text renders as plain text.

## Grants

| Route | Purpose |
| --- | --- |
| `GET /api/v1/admin/mcp-upstreams/{id}/grants` | `{app_grants, user_grants, group_grants}` on this upstream's tools |
| `POST /api/v1/admin/mcp-upstreams/{id}/grants` | `{kind: app, user or group, target_id, tool_name}`: `201` when added, `200` with `changed: 0` when it existed, `404` for an unknown tool or target |
| `DELETE /api/v1/admin/mcp-upstreams/{id}/grants` | Same JSON body: `200` with `changed` |

A principal's `target_id` is its UUID; apps and groups use their ids. Grants are audited as `mcp_tool_grant.create` and `mcp_tool_grant.delete`. Resource grants (`/api/v1/admin/grants`) refuse the `mcp.call` operation, and `authorize` never matches it to a resource.

## Calls on `/mcp`

A key needs the `mcp.call` scope (`POST /api/v1/admin/api-keys`, not in the default scopes). `tools/list` then adds each tool where the key is still unrevoked and unexpired, the upstream is on, the tool is approved for the hash it has now and still listed upstream, the key's app is enabled and the caller can open it, and both an app grant and a user or group grant name that tool. It is named `upstream__<upstream_id>__<tool_name>` and carries the pinned `description`, `inputSchema`, and `annotations`, never live upstream text. A name in `tools/call` is matched whole against that form in one SQL statement, never split on `__`. Upstream tools come 200 to a page in byte order of their names, after the governed tools on the first page; `result.nextCursor` names the next page, and `params.cursor` asks for it. A cursor that is not a string, too long, or not an `upstream__` name is `-32602`.

A `tools/call` passes three gates:

1. **Authorization and input**: the scope and the statement above, then the arguments against the pinned `inputSchema` (`type`, `required`, `properties`, `additionalProperties`, `enum`, `const`, `minLength`, `maxLength`, `minimum`, `maximum`, `items`, `minItems`, `maxItems`; depth 32 and 20,000 values over all the arguments). A schema may also carry `title`, `description`, `$id`, `$comment`, `default`, `examples`, `readOnly`, `writeOnly`, and `deprecated`, plus a `$schema` naming draft-07, 2019-09, or 2020-12. Other keywords or dialects, unknown or repeated type names, and malformed keywords are refused. The values of `enum`, `const`, and `required` count toward the schema depth and size limits. Each call has a separate comparison work limit. Numbers compare exactly as written, never through floating point. Then input guardrails: an active lock refuses, a block refuses, and a redaction changes what is sent, which must still fit the schema. Hits are recorded before that check, so they count toward a lock even when the redacted arguments are refused.
2. **Dispatch**: one of eight places for upstream calls in this process (`overloaded` tool error otherwise), then an `mcp_upstream.call_attempt` audit event, committed before anything is sent (a call whose attempt cannot be recorded is not made). Then the stored registration is validated again, its credential read, and `initialize` sent over the pinned client. One database statement checks authorization, pin and registration again after `initialize`, so access revoked or an upstream turned off or changed during the handshake stops the call (`upstream_failed`, reason `changed`) before `tools/call` and its arguments are sent. A revoke committed after this check may leave the admitted call in flight. All of it is bounded by 30 seconds (or `model_timeout_secs`) and 1 MiB.
3. **Output**: a result whose `content` is not an array of objects, or whose `isError` is not a boolean, is an `upstream_failed` tool error (reason `malformed`), never `ok`. Only `text` content and an object `structuredContent` are passed on (`unsupported_content` otherwise). Output guardrails run over the whole result and may redact or block it (`content_filter`). An answer repeating the credential, an upstream JSON-RPC error, or a protocol failure is an `upstream_failed` tool error with a fixed reason; upstream error text is never passed on.

An unknown name, a missing scope, and a tool the key may not call all answer JSON-RPC `-32602 Unknown MCP tool.`, so names cannot be probed. Arguments outside the schema are `-32602` with the failing place; a caller without access to the app, or locked by a guardrail, gets `-32002`. Each dispatched call leaves a `resource_requests` row (`operation` `mcp.call`, `resource_id` `mcp:<upstream_id>`), an `execute_tool` span, process metrics, an `mcp_upstream.call_attempt` audit event (upstream id, tool name, `definition_sha256`, app id, and API key id) and an `mcp_upstream_tool.call` audit event with the upstream id, tool name, `definition_sha256`, outcome, and duration. None of them holds arguments or results. A call cut off mid-exchange still has its attempt on record.

## Recovery

A restore carries over upstream disablement and private-network restrictions. A registration pointing at a retired endpoint is disabled and loses private-network access. A tool keeps approval only if the live endpoint and approved definition hash still match. Recovery also removes tool grants live no longer has ([RECOVERY.md](RECOVERY.md)). Backups from before migrations 2023 and 2024 still reconcile, and a live database left before either by a failed upgrade can still be read: it lists none of those rows, so the copy keeps none of them on.

# MCP Protocol Versions on `POST /mcp`

`POST /mcp` serves two MCP protocol versions on one endpoint with the same key, scopes, grants, and execution paths. This page covers how a request picks its version and how each version refuses bad requests. Tools, prompts, resources, and grants are in [MCP-AND-GATEWAY.md](MCP-AND-GATEWAY.md#3-governed-streamable-http-mcp-server-mcp).

The version a caller speaks here is separate from the one Kurokeep speaks to a registered upstream. That one comes from the upstream's last sync, and a modern call to it falls back to the legacy handshake once, and only on a version refusal to that call ([MCP-UPSTREAMS.md](MCP-UPSTREAMS.md#calls-on-mcp)).

## Picking a version

- **`2025-03-26`** (legacy): `initialize` (with or without params) returns `2025-03-26`, then `notifications/initialized` (`202`), `ping`, and the business methods. A request without MCP headers is legacy. A legacy request after `initialize` may send `MCP-Protocol-Version: 2025-03-26` or omit it. If it names another handshake revision (`2024-11-05`, `2025-06-18`, or `2025-11-25`), it answers `400 -32022`, because Kurokeep serves only `2025-03-26` through the handshake (2025-11-25 transport, Protocol Version Header). `initialize` itself is not checked, so a newer client can still negotiate down.
- **`2026-07-28`** (modern): `server/discover` or any business method, with no handshake. A request is modern if `params._meta` has an `io.modelcontextprotocol/` key, `Mcp-Method` or `Mcp-Name` is sent, or `MCP-Protocol-Version` names a version that is not a handshake revision.

`server/discover` lists `supportedVersions: ["2026-07-28", "2025-03-26"]`. Every `-32022` carries the same list in `data.supported`, with the version asked for in `data.requested`.

## Modern request checks

A modern request needs `_meta` `protocolVersion` and an object `clientCapabilities`, plus `MCP-Protocol-Version`, `Mcp-Method`, and, for `tools/call`, `prompts/get`, and `resources/read`, `Mcp-Name` (plain or `=?base64?...?=`). Checks run in this order, before any tool, query, or spend:

1. The body is a JSON-RPC request: `jsonrpc` is the string `"2.0"`, `method` is a non-empty string, and `id` is a string or an integer. Otherwise `400 -32600`. An absent `id` makes a notification (`202`); an explicit `null` is invalid. A modern error response omits `id` when the id is unknown or invalid, because the `2026-07-28` error schema allows a string, an integer, or no id, never `null`. This includes refusals from the key and admission middleware when the headers mark the request modern.
2. A missing or repeated `MCP-Protocol-Version`, `Mcp-Method`, or `Mcp-Name` is `400 -32020`. So is an `Mcp-Name` on a method with no name field, such as `tools/list`.
3. Bad `_meta` is `400 -32602`.
4. A header that differs from the body is `400 -32020`. So is an `Mcp-Name` whose body value (`params.name` or `params.uri`) is missing.
5. A `_meta` version other than `2026-07-28` is `400 -32022`. `2025-03-26` is served only through `initialize`.

Modern `initialize`, `ping`, and unknown methods are `404 -32601`. Refusals that are `-32002` in legacy are `-32602` in modern. Results carry `resultType: "complete"` and server identity in `_meta`; discovery, lists, and `resources/read` add `ttlMs: 0` and `cacheScope: "private"`. No method needs a client capability, so `-32021` is not used. `Mcp-Param-*` headers are not checked yet.

## Shared refusals

- Valid JSON that is not a JSON-RPC request is `-32600` in both versions (legacy keeps HTTP `200`). A body that is not JSON is `-32700`. Legacy still echoes any `id` and treats `null` as absent.
- A request whose envelope, `params`, or `params._meta` repeats a key is refused before its era is read from the body, since a parser that keeps the first copy would read it differently. The era then comes from the headers alone. Without modern headers the answer is `200 -32700` with `id: null`; with them it is `400 -32600` with no `id`. A body that is not JSON with modern headers is `400 -32700` with no `id`. Keys deeper than `params._meta`, such as tool arguments, are not checked.
- Two legacy answers changed from the old typed parser. First, that parser refused only a repeated `jsonrpc`, `id`, `method`, or `params`. It accepted a repeated unknown top-level key, or any repeated key inside `params` or `params._meta`, and the last copy won. Such a body is now refused with `200 -32700` and `id: null`. Second, a body with no `method`, or with a `method` or `jsonrpc` that is not a string, was `200 -32700` with `id: null`. It is now `200 -32600` and echoes the `id` the client sent.
- A present `Origin` that is not the origin's public URL answers `403` with an empty body in both versions, before the key is checked. The `2025-11-25` and `2026-07-28` transports allow an empty body here, `2025-03-26` sets no body format, and `2026-07-28` forbids the `-32002` code.
- Every other `403` from the gateway middleware (a disabled key owner, a disabled app, or a key used on the wrong app origin) follows one rule. Legacy requests keep the `-32002` JSON-RPC body with `id: null`. Requests whose headers mark them modern get an empty `403`, since `2026-07-28` forbids `-32002`. A request marked modern only by its body gets the legacy body; it lacks the required headers, so it is never a valid modern request. Inside the handler, a modern refusal that legacy answers with `-32002` uses `-32602` instead.

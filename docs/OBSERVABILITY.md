# Observability

Kurokeep emits structured JSON logs, propagates W3C Trace Context headers, and optionally exports OpenTelemetry GenAI (`gen_ai.*`) traces and cumulative metrics over OTLP/HTTP JSON without logging request bodies, headers, cookies, tokens, SQL rows, or raw `tracestate`.

Related contracts: [ARCHITECTURE.md](ARCHITECTURE.md), [CONFIGURATION.md](CONFIGURATION.md), and [HTTP-ROUTES.md](HTTP-ROUTES.md).

## W3C Trace Context propagation

`crates/kernel/src/trace_context.rs`, `crates/kernel/src/telemetry_config.rs`, and `crates/kernel/src/context.rs` implement W3C Trace Context handling in `resolve_origin`:

- **Inbound `traceparent`**: Requests are parsed strictly as W3C version `00` (`55` ASCII bytes, lowercase hex `trace_id` and `parent_id`, both non-zero). Multiple `traceparent` headers are rejected per W3C section 3.2.4.
- **Sampling modes**: When `[telemetry]` OTLP export is configured (`endpoint` set), root sampling follows `sample_ratio`, and `respect_parent_sampling` controls whether upstream `sampled` flags can sample traces (default `false` at untrusted ingress). When OTLP export is unconfigured, valid inbound traces preserve their sampled flag and absent, duplicate, or invalid `traceparent` headers start a fresh unsampled root (`sampled = false`, `parent_span_id = None`) using unmasked CSPRNG bytes.
- **Outbound `traceparent`**: Every recognized-origin response sets `x-mw-request-id` and `traceparent` (`00-<trace_id>-<span_id>-<01|00>`), preserving only the sampled flag bit (`0x01`) and clearing higher flag bits.
- **Bounded `tracestate`**: Accepted only when `traceparent` is valid. Non-UTF-8 values, control characters (`< 0x20` or `0x7f`), total sizes over `512` bytes, lists over `32` non-empty members, keys or values over `256` characters, and invalid W3C key/value syntax cause `tracestate` to be dropped silently without failing the request or invalidating `traceparent`. Duplicate keys keep the first entry. `tracestate` is never echoed on HTTP responses or written to logs.
- **Early `421 unknown_origin` exit**: Unrecognized `Host` requests return `421 unknown_origin` before span creation, `TraceContext` parsing, or `access_log` emission.

## Spans, OTLP GenAI export, and structured JSON logs

`crates/server/src/telemetry.rs` configures `tracing_subscriber` with JSON output and `.with_current_span(true)`:

- **Log level**: Resolved in order `KUROKEEP_LOG`, `KUROGATE_LOG`, `MW_LOG`, `RUST_LOG`, defaulting to `"info"`. Blank values fall through.
- **Request span (`http_request`)**: Created in `crates/kernel/src/context.rs` for recognized origins with `request_id`, `trace_id`, `span_id`, `parent_span_id`, `sampled`, `origin_kind`, `app_id`, `method`, `surface`, `status`, and `latency_ms`. Both `method` and `surface` are mapped to fixed `&'static str` sets to keep cardinality bounded.
- **Access logs**: `access_log` in `crates/server/src/telemetry.rs` runs inside `resolve_origin` in `crates/server/src/main.rs`. `GET /healthz` logs at `DEBUG`; all other recognized-origin requests (including `503 overloaded` admission refusals) emit `INFO` `"request completed"` with `status`, `latency_ms`, `request_id`, `trace_id`, and `span_id`.
- **Error correlation**: `crates/kernel/src/error.rs` includes `request_id`, `trace_id`, and `span_id` from the active task-local scopes in `ApiError::internal` and database pool unavailability warnings without changing the HTTP error body schema.
- **OTLP/HTTP JSON GenAI export**: When `[telemetry]` configures a collector URL (`crates/resources/src/telemetry/mod.rs`), Kurokeep exports `gen_ai.*` traces and cumulative histograms over a bounded non-blocking queue alongside `/metrics` Prometheus exposition ([MCP-AND-GATEWAY.md](MCP-AND-GATEWAY.md)).

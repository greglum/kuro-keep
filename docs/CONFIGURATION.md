# Configuration and Environment Variables

Kurokeep reads deployment settings from a TOML file validated at startup (`crates/kernel/src/config.rs`) and resolves operational environment variables with `KUROKEEP_*` primary names and `KUROGATE_*`, `MW_*`, and `MIDDLEWARE_*` compatibility aliases (`crates/kernel/src/env.rs`).

Related contracts: [ARCHITECTURE.md](ARCHITECTURE.md), [OBSERVABILITY.md](OBSERVABILITY.md), and [OPERATIONS.md](OPERATIONS.md).

## Environment variable precedence

Non-secret configuration lookups in `crates/kernel/src/env.rs` treat unset or whitespace-empty values (`trim().is_empty()`) as absent so Compose `${VAR:-}` expansions fall back cleanly:

| Setting | Order of precedence | Default / behavior | Owner |
| --- | --- | --- | --- |
| Config file path | `--config`, `KUROKEEP_CONFIG`, `KUROGATE_CONFIG`, `MW_CONFIG`, `MIDDLEWARE_CONFIG` | Required for server/DB CLI commands | `crates/server/src/main.rs` |
| Log filter | `KUROKEEP_LOG`, `KUROGATE_LOG`, `MW_LOG`, `RUST_LOG` | `"info"` | `crates/server/src/telemetry.rs` |
| Runtime environment | `KUROKEEP_ENV`, `KUROGATE_ENV`, `MW_ENV`, `MIDDLEWARE_ENV` | Unset (non-production) | `crates/kernel/src/env.rs` |
| Server test DB URL | `MW_TEST_DATABASE_URL`, `KUROKEEP_TEST_DATABASE_URL`, `KUROGATE_TEST_DATABASE_URL` | Runner-assigned URL first; local test default | `crates/server/src/main.rs` |

## Production runtime environment check

`Config::validate_runtime_env` (`crates/kernel/src/config.rs`) runs at startup after `Config::load` in `crates/server/src/main.rs` (including `check-config`). When `KUROKEEP_ENV`, `KUROGATE_ENV`, `MW_ENV`, or `MIDDLEWARE_ENV` resolves to `prod` or `production` (case-insensitive), startup fails if either `dev_insecure_cookies` or `dev_fixture_providers` is enabled.

## Secret reference resolution

`SecretRef` (`crates/kernel/src/secret.rs`) resolves `env:NAME` and `file:/absolute/path` references via `SecretRef::resolve` and `SecretRef::resolve_blocking_pool`:

- **Fail-closed empty primaries**: If a primary environment variable is present with an empty value (such as `""` or trailing newline only), resolution fails closed instead of falling back to aliases. Only `NotPresent` falls back.
- **Scoped directional compatibility**: Directional fallback applies only to non-connection `env:KUROKEEP_*` (`KUROKEEP_*` -> `KUROGATE_*` -> `MW_*` -> `MIDDLEWARE_*`) and `env:KUROGATE_*` (`KUROGATE_*` -> `MW_*` -> `MIDDLEWARE_*`) references. References starting with `env:MW_*` or `*_CONN_*` stay isolated to the exact named variable so resource credentials (`crates/resources/src/sql/database_ref.rs`), connection credentials (`env:KUROKEEP_CONN_*` in `crates/resources/src/connection/secrets.rs`), and reserved control-secret validation (`crates/resources/src/config.rs`) keep strict credential isolation.

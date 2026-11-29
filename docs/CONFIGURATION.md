# Configuration and Environment Variables

KuroGate reads deployment settings from a TOML file validated at startup (`crates/kernel/src/config.rs`) and resolves operational environment variables with `KUROGATE_*` primary names and `MW_*` / `MIDDLEWARE_*` compatibility aliases (`crates/kernel/src/env.rs`).

Related contracts: [ARCHITECTURE.md](ARCHITECTURE.md) and [OPERATIONS.md](OPERATIONS.md).

## Environment variable precedence

Non-secret configuration lookups in `crates/kernel/src/env.rs` treat unset or whitespace-empty values (`trim().is_empty()`) as absent so Compose `${VAR:-}` expansions fall back cleanly:

| Setting | Order of precedence | Default / behavior | Owner |
| --- | --- | --- | --- |
| Config file path | `--config`, `KUROGATE_CONFIG`, `MW_CONFIG`, `MIDDLEWARE_CONFIG` | Required for server/DB CLI commands | `crates/server/src/main.rs` |
| Log filter | `KUROGATE_LOG`, `MW_LOG`, `RUST_LOG` | `"info"` | `crates/server/src/telemetry.rs` |
| Runtime environment | `KUROGATE_ENV`, `MW_ENV`, `MIDDLEWARE_ENV` | Unset (non-production) | `crates/kernel/src/env.rs` |
| Server test DB URL | `KUROGATE_TEST_DATABASE_URL`, `MW_TEST_DATABASE_URL` | Local test default | `crates/server/src/main.rs` |

## Production runtime environment check

`Config::validate_runtime_env` (`crates/kernel/src/config.rs`) runs at startup after `Config::load` in `crates/server/src/main.rs` (including `check-config`). When `KUROGATE_ENV`, `MW_ENV`, or `MIDDLEWARE_ENV` resolves to `prod` or `production` (case-insensitive), startup fails if either `dev_insecure_cookies` or `dev_fixture_providers` is enabled.

## Secret reference resolution

`SecretRef` (`crates/kernel/src/secret.rs`) resolves `env:NAME` and `file:/absolute/path` references:

- **Fail-closed empty primaries**: If a primary environment variable is present with an empty value (such as `""` or trailing newline only), resolution fails closed instead of falling back to aliases. Only `NotPresent` falls back.
- **Scoped references (`SecretRef::resolve`)**: Directional fallback applies only to `env:KUROGATE_*` references (`KUROGATE_*` -> `MW_*` -> `MIDDLEWARE_*`). References starting with `env:MW_*` stay isolated to the exact `MW_*` variable so resource credentials (`crates/resources/src/sql/database_ref.rs`) and connection credentials (`env:MW_CONN_*` in `crates/resources/src/connection/secrets.rs`) cannot read host-level aliases.
- **Host config secrets (`SecretRef::resolve_host_blocking_pool`)**: Used by `Kernel::connect` (`crates/kernel/src/lib.rs`) for `database_url`, allowing bidirectional `KUROGATE_*`, `MW_*`, and `MIDDLEWARE_*` fallback for the control database reference while preserving fail-closed empty-value behavior.

# Security Policy

## Reporting a vulnerability

Report suspected security vulnerabilities privately to `greg@greglum.com`.

Do not open a public GitHub issue or pull request for an undisclosed vulnerability. Include steps to reproduce, affected routes or modules, and any suggested fix.

## Supported versions

KuroGate is currently pre-1.0 (`0.1.0`). Security fixes target `main` and the latest tagged release.

## Architectural security boundaries

- **Memory safety**: Workspace lints set `unsafe_code = "forbid"`.
- **Fail-closed authorization**: Requests require resolved origins, authenticated sessions (or explicit public-app visibility where allowed), CSRF checks on state-changing browser routes, and three-way grants (`app`, `user`, `resource`).
- **Database isolation**: SQL resources accept lexed `SELECT`/`WITH` read-only statements on dedicated reader roles with statement timeouts and row caps.
- **Secret handling**: Secrets load via `file:` or `env:` references, never baked into container images, config files, or logs.
- **SSRF & egress controls**: Model and search connections check private network egress rules (`connections.allow_private_networks` defaults off), and container images run read-only as unprivileged UID `10001`.
- **Supply chain**: Base container images and release deployments are pinned by SHA-256 digest (`deploy/releases.lock`, `deploy/Dockerfile`), with CI provenance and vulnerability auditing.

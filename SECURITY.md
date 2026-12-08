# Security Policy

## Reporting a vulnerability

Report suspected security vulnerabilities privately through [GitHub Private Vulnerability Reporting](https://github.com/greglum/kuro-keep/security/advisories/new) or by email to `greg@greglum.com`.

Do not open a public GitHub issue or pull request for an undisclosed vulnerability. Include steps to reproduce, affected routes or modules, and any suggested mitigation. We aim to acknowledge reports within 3 business days and coordinate a fix before public disclosure.

## Supported versions

Kurokeep is currently pre-1.0 (`0.5.x`). Security fixes target `main` and the latest tagged release.

## Architectural security boundaries

- **Memory safety**: Workspace lints set `unsafe_code = "forbid"`, and Clippy denies `unwrap_used`, `todo`, and `dbg_macro`.
- **Fail-closed authorization**: Requests require resolved origins, authenticated sessions (or explicit public-app visibility where allowed), CSRF tokens and matching `Origin` headers on state-changing browser routes, and three-way grants (`app`, `user`, `resource`).
- **Database isolation**: SQL resources accept lexed `SELECT`/`WITH` read-only statements on dedicated reader roles with statement timeouts and row caps.
- **Secret handling**: Secrets load via `file:` or `env:` references, never baked into container images, config files, or logs.
- **SSRF and egress controls**: Model, search, and provider connections check private-network egress allowlists (`allow_private_network` defaults off) with IP pinning, and container images run read-only as unprivileged UID `10001`.
- **Supply chain**: Base container images and release deployments are pinned by SHA-256 digest (`deploy/Dockerfile`), with CI provenance, `cargo audit`, `cargo deny`, and `gitleaks` checks.

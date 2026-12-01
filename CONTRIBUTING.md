# Contributing to Kurokeep

Kurokeep welcomes focused bug fixes, adapter hardening, gateway improvements, and console refinements that preserve its core safety and portability invariants.

## Development setup

1. Install the Rust toolchain pinned in `rust-toolchain.toml`.
2. Install the Node version pinned in `console/.nvmrc` (`fnm use` or `nvm use` inside `console/`).
3. Ensure Docker (or Colima on macOS) is running for `pgvector` test databases and container smoke checks.
4. Install `shellcheck` if editing scripts under `scripts/` or `deploy/`.

## Verification before submitting a pull request

Run the full check suite from the repository root:

```bash
make check
```

If you change dependencies, run:

```bash
make audit
```

If you change packaging or container scripts (`deploy/` or `scripts/`), run the packaging checks. `make check-kubernetes` runs `make helm-lint` and validates the kustomization and Helm renders with `kubeconform`; it needs `kubectl`, `helm`, and `kubeconform`.

```bash
make check-shell
make test-probes
make check-kubernetes
make compose-config
make docker-build
```

## Coding standards

- Keep `unsafe_code = "forbid"` untouched.
- Never introduce `.unwrap()` or panic-prone shortcuts in library or binary code (`clippy` denies `unwrap_used`, `todo`, `dbg_macro`).
- Every new route must enforce capability authorization (`authorize`) and explicit request/body limits.
- Keep functions short and cohesive. Put source files under `crates/*/src/` according to behavior ownership (`docs/ARCHITECTURE.md`).
- Document non-obvious invariants and update matching `docs/*.md` files in the same change.
- Add or extend deterministic integration tests in `crates/*/tests/` using `crates/fixtures` rather than live paid APIs.
- Keep new gateway features idiomatic to Kurokeep: clean PostgreSQL schemas, typed kernel errors, fail-closed capability checks, and bounded resource usage.

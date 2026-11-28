# Contributing to KuroGate

KuroGate welcomes focused bug fixes, adapter hardening, gateway improvements, and console refinements that preserve its core safety and portability invariants.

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

If you change packaging or container scripts, verify Docker builds and compose configs:

```bash
make docker-build
bash deploy/host/tests/apply-release-probe.sh
bash deploy/host/tests/pull-update-probe.sh
```

## Coding standards

- Keep `unsafe_code = "forbid"` untouched.
- Never introduce `.unwrap()` or panic-prone shortcuts in library or binary code (`clippy` denies `unwrap_used`, `todo`, `dbg_macro`).
- Every new route must enforce capability authorization (`authorize`) and explicit request/body limits.
- Keep functions short and cohesive. Put source files under `crates/*/src/` according to behavior ownership (`docs/ARCHITECTURE.md`).
- Document non-obvious invariants and update matching `docs/*.md` files in the same change.
- Add or extend deterministic integration tests in `crates/*/tests/` using `crates/fixtures` rather than live paid APIs.
- Porting patterns from SEMOSS? Follow `.claude/skills/semoss-feature-port/SKILL.md`: translate contracts and edge cases into clean Rust without copying Java OOP layers or string-based DSLs.

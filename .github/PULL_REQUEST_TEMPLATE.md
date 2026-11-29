## Summary

<!-- Explain what this change does and why. Reference any related issue. -->

## Verification

- [ ] `make check` passed locally
- [ ] `make audit` passed (if `Cargo.toml` / `Cargo.lock` or `package*.json` changed)
- [ ] Packaging/deployment checks (`make helm-lint`, `make compose-config`, `make test-probes`) passed (if `deploy/` or `scripts/` changed)
- [ ] Matching docs under `docs/` (and `docs/ARCHITECTURE.md` / `docs/HTTP-ROUTES.md` / `docs/HTTP-ROUTES-APP.md`) updated; for changed operator behavior, install, upgrade, and demo guides outside the diff checked too

## Invariants check

- [ ] Zero `unsafe` code, zero `.unwrap()` / `todo!` / `dbg!` in production crates
- [ ] New or changed routes enforce origin resolution, auth/CSRF, capability authorization, and bounded body/resource limits
- [ ] Added or extended deterministic fixture tests (`crates/fixtures` / `console/test/`) with no live paid API calls or leaked secrets

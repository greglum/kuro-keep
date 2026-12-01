## Summary

<!-- Explain what this change does and why. Reference any related issue. -->

## Verification

- [ ] `make check` passed locally
- [ ] `make audit` passed (if `Cargo.toml` / `Cargo.lock` or `package*.json` changed)
- [ ] Packaging/deployment checks (`make check-shell`, `make test-probes`, `make check-kubernetes` (includes `make helm-lint`), `make compose-config`, `make docker-build`) passed (if `deploy/` or `scripts/` changed)
- [ ] Updated affected docs and contracts in `docs/`. For operator changes, check install, upgrade, and demo guides even when those files are outside the diff.

## Invariants check

- [ ] Zero `unsafe` code, zero `.unwrap()` / `todo!` / `dbg!` in production crates
- [ ] New or changed routes enforce origin resolution, auth/CSRF, capability authorization, and bounded body/resource limits
- [ ] Added or extended deterministic fixture tests (`crates/fixtures` / `console/test/`) with no live paid API calls or leaked secrets

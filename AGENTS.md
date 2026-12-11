# Kurokeep

Checks:
- `make check` (`fmt-check`, `clippy`, `check-rustdoc`, `test-rust`, `test-console`, `check-invariants`, `check-docs`, `check-shell`)
- `make test-rust ARGS="-p <crate> <test>"`
- `npm --prefix console run typecheck && npm --prefix console run lint && npm --prefix console test`

On the shared Mac, use focused checks while editing. Run full checks and mutation
batches through `~/.local/bin/heavy-job --` once at the batch entry point. GitHub
CI runs the PR gates, and Nightly Quality & Security runs the broader checks.

# Local demo and end-to-end proof

A credential-free stack: PostgreSQL with pgvector, the middleware, a fixture OIDC issuer and a
deterministic model provider. Nothing calls a paid service. Every value in
`deploy/compose.local.yaml` is a development value.

## Run the stack

Colima shares only `$HOME` with containers, so run Compose from a directory under it: this
directory, or an export (`scripts/export.sh --worktree .local/e2e-export`).

```
docker compose -f deploy/compose.local.yaml up --build -d
```

The one-shot `seed` service migrates the control database, creates the `facts` and `vec` schemas
and their read-only roles in `mw_resources`, registers the `facts-sql`, `docs-vector` and
`fixture-model` resources, and loads the synthetic handbook corpus (`deploy/local/seed`). It
creates no apps or grants.

Open http://console.localhost:8080 and sign in. The fixture issuer offers `operator-1` (a
bootstrap operator), `user-1` and `user-2`. Register apps, upload releases and grant access in
the console, or run the proof below, which does all of it through the API.

| Origin                                                                           | Serves                                                            |
| -------------------------------------------------------------------------------- | ----------------------------------------------------------------- |
| `console.localhost:8080`                                                         | Management console and `/api/v1`                                  |
| `portfolio.localhost:8080`, `workbench.localhost:8080`, `fixture.localhost:8080` | App releases and `/_mw/api/v1`                                    |
| `preview.localhost:8080`                                                         | Operator previews                                                 |
| `127.0.0.1:19090`, `127.0.0.1:9091`                                              | Fixture issuer, model fixture (`GET /v1/dispatches` counts calls) |

`docker compose -f deploy/compose.local.yaml down -v` removes everything, data included.

## End-to-end proof

```
CHROME_PATH=<chrome-headless-shell> PLAYWRIGHT_CORE=<playwright-core dir> AXE_CORE=<axe-core dir> scripts/e2e-local.sh --fresh --stack-dir .local/e2e-export
```

Inputs in `.local/e2e/`: `portfolio.tar.gz` (a `middleware pack` release `5.0.0-test1`) and
`policy.json` (its app record with the header policy). To make the archive in the parent repository: build the
portfolio with `PORTFOLIO_RELEASE_BASE=/_r/5.0.0-test1/`, write its pack spec with
`node scripts/middleware/portfolio-release.mjs --release 5.0.0-test1 --out spec.json`, then run
`middleware pack <dist> portfolio 5.0.0-test1 spec.json portfolio.tar.gz` (the image's entrypoint
is `middleware`). Browser checks use chrome-headless-shell
(`$CHROME_PATH`) with the `playwright-core` and `axe-core` packages named above. Check `c`
(public baseline) needs the parent repository's capture tool and is SKIPPED in a clean export.

The script records PASS, FAIL or SKIPPED per check (a failed check skips the checks that depend
on it) in `docs/specs/middleware-evidence/e2e-local-<date>.json` when run inside the parent
repository (`.local/e2e/e2e-local-<date>.json` in a clean export), with no cookies, tokens, keys
or preview URLs, and screenshots in `.local/e2e-shots/`. It exits non-zero unless every check
passes. The profile `e2e` services `middleware-subpath` (console at `/platform/`, port 8081) and
`middleware-restore` (a restored copy, port 8082) start only during their checks. Iterate with `--only`
on a fresh stack, keeping the dependency order (later checks use state from earlier ones, and app
creation expects an empty database); the proof is one full run from `--fresh`.

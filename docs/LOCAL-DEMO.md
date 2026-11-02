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

Three one-shot services (`seed-migrate`, `seed-sql`, `seed`) migrate the control database,
create the `facts` and `vec` schemas and their read-only roles in `mw_resources`, register
the `facts-sql`, `docs-vector` and `fixture-model` resources, and load the synthetic handbook corpus (`deploy/local/seed`). They
create no apps or grants.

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
`policy.json` (its app record with the header policy). To make the archive in the parent
repository: build the portfolio with `PORTFOLIO_RELEASE_BASE=/_r/5.0.0-test1/`, write its pack
spec with `node scripts/middleware/portfolio-release.mjs --release 5.0.0-test1 --out spec.json`,
then run `middleware pack <dist> portfolio 5.0.0-test1 spec.json portfolio.tar.gz`. Check `c`
(public baseline) needs the parent repository's capture tool and is SKIPPED in a clean export.

The script records PASS, FAIL or SKIPPED per check, with no cookies, tokens, keys or preview URLs,
in `docs/specs/middleware-evidence/` in the parent repository (`.local/e2e/` in a clean export),
and exits non-zero unless every check passes. `--only` is for iteration on a fresh stack (later
checks use state from earlier ones); the proof is one full run from `--fresh`.

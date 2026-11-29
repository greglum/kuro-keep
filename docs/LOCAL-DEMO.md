# Local demo and end-to-end proof

A credential-free stack: PostgreSQL with pgvector, Kurokeep, a fixture OIDC issuer, and a
deterministic model provider. Nothing calls a paid service. Every value in
`deploy/compose.quickstart.yaml` and `deploy/compose.local.yaml` is a development value.

## Run the quickstart stack

On macOS with Colima, run Compose from a directory under `$HOME` (such as this repository checkout):

```
docker compose -f deploy/compose.quickstart.yaml up -d --build
```

Three one-shot services (`seed-migrate`, `seed-sql`, `seed`) migrate the control database,
create the `facts` and `vec` schemas and their read-only roles in `mw_resources`, register
the `facts-sql`, `docs-vector`, and `fixture-model` resources, load the synthetic handbook corpus
(`deploy/local/seed`), and seed the `workbench` demo app (`MW_SEED_DEMO_APP=1`, ready for Console
API keys and Workbench exploration once a release is uploaded). The development stack
(`deploy/compose.local.yaml`) skips `MW_SEED_DEMO_APP=1` so `scripts/e2e-local.sh` can exercise app
creation through the API cleanly.

Open `http://console.localhost:8080` and sign in. The fixture issuer offers `operator-1` (a
bootstrap operator), `user-1`, and `user-2`.

| Origin | Serves |
| --- | --- |
| `console.localhost:8080` | Management console and `/api/v1` |
| `site.localhost:8080`, `workbench.localhost:8080`, `fixture.localhost:8080` | App releases and `/_mw/api/v1` |
| `preview.localhost:8080` | Operator previews |
| `127.0.0.1:19090`, `127.0.0.1:9091` | Fixture OIDC issuer, deterministic model fixture (`GET /v1/dispatches` counts calls) |

`docker compose -f deploy/compose.quickstart.yaml down -v` removes everything, data included.

## End-to-end proof

```
CHROME_PATH=<chrome-headless-shell> PLAYWRIGHT_CORE=<playwright-core dir> AXE_CORE=<axe-core dir> scripts/e2e-local.sh --fresh
```

By default `scripts/e2e-local.sh` generates synthetic demo release archives with `kurokeep pack`
using the local `kurokeep-local:dev` image. Optionally place a custom `demo-site.tar.gz` and
`policy.json` in `.local/e2e/` to test a custom frontend bundle. The script records PASS, FAIL, or
SKIPPED per check in `.local/e2e/` (with no cookies, tokens, keys, or preview URLs) and exits
non-zero unless every check passes.

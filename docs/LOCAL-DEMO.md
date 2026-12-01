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
| `pv-<label>.preview.localhost:8080` | Operator previews on individually minted hosts |
| `127.0.0.1:19090`, `127.0.0.1:9091` | Fixture OIDC issuer, deterministic model fixture (`GET /v1/dispatches` counts calls) |

`docker compose -f deploy/compose.quickstart.yaml down -v` removes everything, data included.

## End-to-end proof

```
CHROME_PATH=<chrome-headless-shell> PLAYWRIGHT_CORE=<playwright-core dir> AXE_CORE=<axe-core dir> \
  scripts/e2e-local.sh --fresh --build --project kurokeep-e2e-example
```

Choose a new Compose project name for each fresh run. The runner refuses a name with existing
containers, volumes, or networks. It leaves the new stack available for inspection. To run
alongside another stack, pass `--compose-override FILE` with alternate published ports and set
`E2E_APP_PORT`, `E2E_SUBPATH_PORT`, `E2E_RESTORE_PORT`, `E2E_OIDC_PORT`, and `E2E_MODEL_PORT`
to match. Update the fixture issuer and public URLs in the overridden configs and redirect list.

To iterate on a few checks against a running stack, pass `--only` with check ids from
`scripts/e2e/run.py`. Checks share signed-in sessions and other state in memory, so the list
must include every check the selected ones depend on. The runner never adds them itself, since
some change server state. If one is missing, it exits with status 2 before any Docker work and
prints a list that would work, for example `check e needs a, b, d (missing a, b, d). Run --only a,b,d,e`.

By default `scripts/e2e-local.sh` generates synthetic demo release archives with `kurokeep pack`
using the running fixture server image. With a named project, the script writes evidence to
that project's subdirectory under `.local/e2e/`. Optionally place a custom `demo-site.tar.gz`
and `policy.json` there to test a custom frontend bundle. Evidence records PASS, FAIL, or
SKIPPED per check (with no cookies, tokens, keys, or preview URLs). The script exits non-zero
unless every check passes.

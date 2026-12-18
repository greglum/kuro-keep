# Local demo and end-to-end proof

A credential-free stack: PostgreSQL with pgvector, Kurokeep, a fixture OIDC issuer, and a
deterministic model provider. Nothing calls a paid service. Every value in
`deploy/compose.quickstart.yaml` and `deploy/compose.local.yaml` is a development value.

## Run the quickstart stack

On macOS with Colima, run Compose from a directory under `$HOME` (such as this repository checkout).

```
docker compose -f deploy/compose.quickstart.yaml up -d           # published images
docker compose -f deploy/compose.quickstart.yaml up -d --build   # this source tree
```

Four one-shot services prepare the stack, and running `up` again changes nothing they already did:

- `seed-migrate` migrates the control database.
- `seed-sql` creates the `facts` and `vec` schemas and their read-only roles in `mw_resources`,
  registers the `facts-sql`, `docs-vector` and `fixture-model` resources, and adds the `workbench`
  demo app (`MW_SEED_DEMO_APP=1`) with its grants, budget, guardrail, prompt and route.
- `seed` loads the synthetic handbook corpus (`deploy/local/seed`).
- `seed-workbench` publishes the Workbench release packed into the image. It leaves the app alone
  if it already has an active release, so after rebuilding a changed Workbench run `down -v` first.

The development stack (`deploy/compose.local.yaml`) skips the demo app and its release so
`scripts/e2e-local.sh` can exercise both through the API.

Open `http://console.localhost:8080` and sign in. The fixture issuer offers `operator-1` (a
bootstrap operator), `user-1`, and `user-2`.

| Origin | Serves |
| --- | --- |
| `console.localhost:8080` | Management console and `/api/v1` |
| `site.localhost:8080`, `workbench.localhost:8080`, `fixture.localhost:8080` | App releases and `/_mw/api/v1` |
| `pv-<label>.preview.localhost:8080` | Operator previews on individually minted hosts |
| `127.0.0.1:19090`, `127.0.0.1:9091` | Fixture OIDC issuer, deterministic model fixture (`GET /v1/dispatches` counts calls) |

`docker compose -f deploy/compose.quickstart.yaml down -v` removes everything, data included.

### What is seeded

| Name | What it is |
| --- | --- |
| `fixture-model` | Deterministic model fixture. Answers `Fixture answer: <your prompt>` |
| `fixture-model-backup` | The same fixture as a second process, the fallback target of `chat-demo` |
| `chat-demo` | Failover route: `fixture-model`, then `fixture-model-backup` |
| `pii-redact-demo` | Input guardrail that redacts emails, phone numbers and SSNs |
| `handbook-brief` | Prompt template with one variable |
| `facts-sql`, `docs-vector` | Read-only SQL operations and the `handbook` corpus |

Stored conversation threads are off by default for every app. To use the Threads panel, choose
**Enable threads** for `workbench` in Console under **Apps**.

### Guided tour

Sign in to the Console and Workbench as `operator-1`. Issue an API key for the `workbench` app and
`operator-1` with the `model.generate` scope under **Access -> API keys**, and use it below.

**Redaction.** Email addresses, phone numbers and SSNs are replaced before the prompt reaches the
model. The fixture repeats what it received, so the answer shows the redacted text:

```
curl http://console.localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer kkp_..." -H "Content-Type: application/json" \
  -d '{"model":"fixture-model","messages":[{"role":"user","content":"Reply to ana@example.com"}]}'
```

**Budget refusal.** Issue a second key with **Monthly budget USD** set to 0. The same call returns
`429 allowance_exhausted`, the model is never called, and the refusal appears in **Operations**.

**Failover.** Stop the first model and call the route:

```
docker compose -f deploy/compose.quickstart.yaml stop model
curl -i http://console.localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer kkp_..." -H "Content-Type: application/json" \
  -d '{"model":"chat-demo","messages":[{"role":"user","content":"Hello"}]}'
docker compose -f deploy/compose.quickstart.yaml start model
```

The answer still arrives, with `x-kurokeep-model: fixture-model-backup`. **Operations** shows the
failed first attempt and the one that answered.

## Quickstart proof

`scripts/quickstart-proof.sh` checks a running quickstart stack: seeds and images, console and
Workbench sign-in, a Workbench answer in a real browser, a scoped API key (200, 403 and 401), a
spend refusal (429), failover, and that each request appears in Operations. It needs Python 3,
Node, `CHROME_PATH` and `PLAYWRIGHT_CORE` (as below). CI runs it on every pull request. It stops and
restarts the `model` service unless you pass `--skip-failover`.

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

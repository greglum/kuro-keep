"""Proof of an existing quickstart stack. See scripts/quickstart-proof.sh --help."""

from __future__ import annotations

import argparse
import json
import os
import re
import signal
import subprocess
import time
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlencode, urljoin, urlsplit
from uuid import UUID, uuid4

from stack import (
    APP_PORT, CONSOLE, DOCKER, MODEL, MW, NODE, OIDC, OIDC_PORT, WORKBENCH,
    Fail, Ledger, Resp, Session, compose, expect, request, sign_in, wait_http,
)

APP = "workbench"
OPERATOR = "operator-1"
USER = "user-1"
PRIMARY = "fixture-model"
BACKUP = "fixture-model-backup"
ROUTE = "chat-demo"
SEEDS = ("seed-migrate", "seed-sql", "seed", "seed-workbench")
DAEMONS = ("postgres", "middleware", "oidc", "model", "model-backup")
OPERATION = "model.generate"
IMAGE_REF = r"[A-Za-z0-9][A-Za-z0-9._:/@-]*"
IMAGE_ID = r"sha256:[a-f0-9]{64}"
INSPECT_FORMAT = (
    '{{index .Config.Labels "com.docker.compose.service"}} '
    "{{.State.Status}} {{.State.ExitCode}} {{.Config.Image}} {{.Image}}"
)


def docker(*args: str) -> str:
    result = subprocess.run([DOCKER, *args], capture_output=True, text=True, timeout=15, check=False)
    expect(result.returncode == 0, f"docker {' '.join(args[:2])} exited {result.returncode}")
    return result.stdout


def compose_call(command: list[str], *args: str) -> str:
    try:
        return compose(*args, command=command, timeout=30)
    except Fail:
        raise Fail(f"Compose {' '.join(args[:3])} failed") from None


def stack_services(command: list[str], expected: str | None, services: dict) -> dict:
    deadline = time.monotonic() + 120
    while True:
        ids = compose_call(command, "ps", "--all", "--quiet", *SEEDS, *DAEMONS).split()
        expect(all(re.fullmatch(r"[a-f0-9]{12,64}", cid) for cid in ids), "invalid Compose container ID")
        rows = docker("container", "inspect", "--format", INSPECT_FORMAT, *ids) if ids else ""
        services.clear()
        for row in rows.splitlines():
            name, state, code, ref, image_id = row.split()
            expect(name in SEEDS + DAEMONS and name not in services, "unexpected or duplicate Compose service")
            expect(bool(re.fullmatch(IMAGE_REF, ref) and re.fullmatch(IMAGE_ID, image_id)), f"{name} has invalid image metadata")
            services[name] = {"state": state, "exit_code": int(code), "image_ref": ref, "image_id": image_id}
        failed_seeds = [name for name in SEEDS if services.get(name, {}).get("state") == "exited"
                        and services[name]["exit_code"] != 0]
        pending = [name for name in DAEMONS if services.get(name, {}).get("state") != "running"]
        pending += [name for name in SEEDS if services.get(name, {}).get("state") != "exited"]
        expect(not failed_seeds, f"seed services exited nonzero: {', '.join(failed_seeds)}")
        if not pending:
            break
        expect(bool(ids) and time.monotonic() < deadline, f"services did not reach the expected state: {', '.join(pending)}")
        time.sleep(1)

    digests_by_id = {}
    for service in services.values():
        image_id = service["image_id"]
        if image_id not in digests_by_id:
            digests = json.loads(docker("image", "inspect", "--format", "{{json .RepoDigests}}", image_id)) or []
            expect(all(re.fullmatch(rf"{IMAGE_REF}@{IMAGE_ID}", digest) for digest in digests), "invalid image repo digest")
            digests_by_id[image_id] = digests
        service["repo_digests"] = digests_by_id[image_id]
    if expected:
        middleware = services["middleware"]
        expect(middleware["image_ref"] == expected, "middleware container was created from a different image ref")
        expected_id = docker("image", "inspect", "--format", "{{.Id}}", expected).strip()
        expect(middleware["image_id"] == expected_id, "middleware image ID differs from the local image for --expect-image")
        for names in (("middleware", "seed-migrate", "seed", "seed-workbench"), ("oidc", "model", "model-backup")):
            expect(len({services[name]["image_id"] for name in names}) == 1, f"{', '.join(names)} do not share one image")
    # Tie localhost traffic to the Compose project whose containers we inspected.
    for port, published in ((8080, APP_PORT), (19090, OIDC_PORT), (9091, urlsplit(MODEL).port)):
        binding = compose_call(command, "port", "middleware", str(port)).strip()
        expect(binding == f"127.0.0.1:{published}", f"middleware container port {port} is not bound to the proof's loopback port")
    wait_http(f"{CONSOLE}/readyz", seconds=30)
    wait_http(f"{OIDC}/.well-known/openid-configuration", seconds=20)
    wait_http(f"{MODEL}/v1/dispatches", seconds=20)
    return {"services": services}


def login(origin: str, subject: str, *, app: bool = False) -> Session:
    try:
        return sign_in(origin, subject, app=app)
    except Fail:
        raise Fail(f"fixture sign-in failed for {subject} on {origin}") from None


def signed_operator() -> tuple[Session, str]:
    console = login(CONSOLE, OPERATOR)
    me = console.get("/me")
    expect(me.status == 200, f"GET /api/v1/me returned HTTP {me.status}")
    expect(me.json["is_operator"] is True and me.json["auth_mode"] == "cookie", "console session is not an operator cookie session")
    principal = me.json["principal"]
    expect(principal["subject"] == OPERATOR and principal["issuer"] == OIDC, "console session has the wrong fixture principal")
    return console, str(UUID(principal["id"]))


class AppAssets(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.scripts: list[str] = []
        self.preloads: list[str] = []

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        if tag == "script" and a.get("src"):
            self.scripts.append(a["src"])
        if tag == "link" and a.get("rel") == "modulepreload" and a.get("href"):
            self.preloads.append(a["href"])


def workbench_assets() -> dict:
    cookies = login(WORKBENCH, OPERATOR, app=True).cookies
    home = request(f"{WORKBENCH}/", headers={"accept": "text/html"}, cookies=cookies)
    release = home.headers.get("x-mw-release", "")
    expect(home.status == 200 and home.headers.get("content-type", "").startswith("text/html"),
           f"Workbench did not serve an HTML document (HTTP {home.status})")
    expect(bool(re.fullmatch(r"workbench@[A-Za-z0-9._-]+", release)), "missing Workbench x-mw-release header")
    assets = AppAssets()
    assets.feed(home.body.decode())
    expect(bool(assets.scripts), "Workbench HTML did not reference any external scripts")
    scripts = set(assets.scripts + assets.preloads)
    for i, src in enumerate(sorted(scripts), 1):
        url = urljoin(f"{WORKBENCH}/", src)
        u = urlsplit(url)
        expect(f"{u.scheme}://{u.netloc}" == WORKBENCH, f"Workbench script {i} is not same-origin")
        asset = request(url, cookies=cookies)
        mime = asset.headers.get("content-type", "").split(";")[0].strip().lower()
        expect(asset.status == 200 and mime in {"text/javascript", "application/javascript"} and bool(asset.body),
               f"Workbench script {i} did not load as JavaScript (HTTP {asset.status})")
    return {"release": release, "javascript_assets": len(scripts)}


def browser_answer(operator_id: str, evidence: dict) -> dict:
    chrome = Path(os.environ.get("CHROME_PATH", "")).resolve()
    core = Path(os.environ.get("PLAYWRIGHT_CORE", "")).resolve()
    expect(chrome.name == "chrome-headless-shell" and os.access(chrome, os.X_OK) and chrome.is_file(),
           "set CHROME_PATH to the Chromium chrome-headless-shell executable")
    expect(bool(os.environ.get("PLAYWRIGHT_CORE")) and core.is_dir(), "set PLAYWRIGHT_CORE to the playwright-core package directory")
    task = {"operatorId": operator_id, "workbench": WORKBENCH, "issuer": OIDC, "nonce": nonce()}
    result = subprocess.run(
        [NODE, str(Path(__file__).with_suffix(".mjs"))],
        input=json.dumps(task), capture_output=True, text=True, timeout=100, check=False,
        env={**os.environ, "CHROME_PATH": str(chrome), "PLAYWRIGHT_CORE": str(core)},
    )
    expect(bool(result.stdout.strip()), f"browser driver exited {result.returncode} without a result")
    report = json.loads(result.stdout)
    evidence.update({field: int(report[field]) for field in ("pageErrors", "consoleErrors", "failedScripts", "scripts")})
    expect(result.returncode == 0 and report["passed"] is True and evidence["scripts"] > 0
           and not any(evidence[x] for x in ("pageErrors", "consoleErrors", "failedScripts")),
           f"Workbench browser check failed at {report['step']}")
    return {**evidence, "subject": OPERATOR, "nonce_rendered": True}


def nonce() -> str:
    # The quickstart's PII policy can match long runs of digits.
    return "proof-" + uuid4().hex.translate(str.maketrans("0123456789", "ghijklmnop"))


def listed(console: Session, path: str, **filters):
    cursor = None
    for _ in range(20):
        query = {"limit": 200, **filters}
        if cursor:
            query["cursor"] = cursor
        response = console.get(f"{path}?{urlencode(query)}")
        expect(response.status == 200, f"GET {path} returned HTTP {response.status}")
        yield from response.json["items"]
        cursor = response.json["next_cursor"]
        if not cursor:
            return
    raise Fail(f"GET {path} exceeded the proof's pagination limit")


def chat(token: str | None, model: str, marker: str) -> Resp:
    return request(
        f"{WORKBENCH}/v1/chat/completions",
        "POST",
        {"model": model, "messages": [{"role": "user", "content": f"What is the proof marker? {marker}"}],
         "max_tokens": 40, "stream": False},
        {"Authorization": f"Bearer {token}"} if token else None,
    )


def request_id(response: Resp, *, allow_body: bool = False) -> str:
    raw = response.headers.get("x-kurokeep-request-id") or response.headers.get("x-mw-request-id")
    if raw is None and allow_body:
        completion_id = response.json.get("id", "")
        if completion_id.startswith("chatcmpl-"):
            raw = completion_id.removeprefix("chatcmpl-")
    expect(bool(raw), "response is missing a request ID")
    return str(UUID(raw))


def check_answer(response: Resp, model: str, marker: str) -> None:
    expect(response.status == 200, f"{model} chat returned HTTP {response.status}")
    body = response.json
    msg = body["choices"][0]["message"]
    expect(body["model"] == model and msg["role"] == "assistant" and marker in msg["content"],
           f"{model} chat did not return the nonce in the assistant's answer")


def request_rows(console: Session, expected: dict[str, str], key_id: str) -> dict:
    rows = {}
    for row in listed(console, "/admin/requests", app=APP):
        rid = row["id"]
        if rid not in expected:
            continue
        expect(row["app_id"] == APP and row["api_key_id"] == key_id and row["operation"] == OPERATION
               and row["resource_id"] == expected[rid], f"Operations row {rid} has incorrect request metadata")
        fields = ("id", "app_id", "resource_id", "operation", "outcome", "billing_state")
        rows[rid] = {field: row[field] for field in fields}
        if len(rows) == len(expected):
            return rows
    raise Fail("Operations requests list was missing request IDs: " + ", ".join(expected.keys() - rows.keys()))


def request_detail(console: Session, rid: str) -> dict:
    response = console.get(f"/admin/requests/{rid}")
    expect(response.status == 200, f"Operations request detail returned HTTP {response.status} for {rid}")
    detail = response.json
    expect(detail["root_request_id"] == rid, f"Operations detail returned the wrong root for {rid}")
    return detail


class KeyProof:
    def __init__(self, console: Session):
        self.console = console
        self.principal: str | None = None
        self.keys: dict[str, tuple[str, str | None]] = {}
        self.grants: list[dict] = []
        self.success: tuple[str, str] | None = None

    def mint(self, principal: str, **limits) -> tuple[str, str]:
        name = nonce()
        self.keys[name] = (principal, None)
        made = self.console.post(
            "/admin/api-keys",
            {"name": name, "app_id": APP, "principal_id": principal, "scopes": [OPERATION], "expires_in_days": 1, **limits},
        )
        expect(made.status == 201, f"create virtual API key returned HTTP {made.status}")
        key = made.json
        key_id = str(UUID(key["id"]))
        self.keys[name] = (principal, key_id)
        token = key["token"]
        expect(key["app_id"] == APP and key["principal_id"] == principal
               and key["scopes"] == [OPERATION] and isinstance(token, str) and token.startswith("kkp_")
               and all(key[k] == v for k, v in limits.items()), "created key does not have the requested scope or limits")
        return key_id, token

    def scoped_key(self) -> dict:
        backup = next((r for r in listed(self.console, "/admin/resources") if r["id"] == BACKUP), None)
        expect(backup is not None and backup["kind"] == "model" and backup["enabled"] is True
               and OPERATION in backup["capabilities"], "the backup fixture is missing or cannot generate")
        app_grants = listed(self.console, "/admin/grants", type="app_resource", app_id=APP, resource_id=BACKUP)
        expect(any(g["operation"] == OPERATION for g in app_grants), "Workbench is missing its backup model grant")
        login(WORKBENCH, USER, app=True)
        principal = next((p for p in listed(self.console, "/admin/principals")
                          if p["subject"] == USER and p["issuer"] == OIDC), None)
        expect(principal is not None and principal["is_operator"] is False and principal["disabled_at"] is None,
               "fixture user-1 was not found as an enabled non-operator")
        self.principal = str(UUID(principal["id"]))
        specs = (
            {"type": "user_app", "principal_id": self.principal, "app_id": APP},
            {"type": "user_resource", "principal_id": self.principal, "resource_id": PRIMARY, "operation": OPERATION},
        )
        grant_status = {}
        for spec in specs:
            result = self.console.post("/admin/grants", spec)
            created = result.status == 201
            if created:
                self.grants.append(spec)
            expect(result.status in (200, 201) and result.json["created"] is created,
                   f"create {spec['type']} grant returned unexpected HTTP {result.status}")
            grant_status[spec["type"]] = "created" if created else "already present"

        key_id, token = self.mint(self.principal)
        models = request(f"{WORKBENCH}/v1/models", headers={"Authorization": f"Bearer {token}"})
        expect(models.status == 200, f"GET /v1/models returned HTTP {models.status}")
        actual = {item["id"] for item in models.json["data"] if item["owned_by"] == "kurokeep"}
        expect(actual == {PRIMARY}, "the scoped key did not list exactly fixture-model as a directly granted model")
        marker = nonce()
        response = chat(token, PRIMARY, marker)
        check_answer(response, PRIMARY, marker)
        rid = request_id(response, allow_body=True)
        self.success = (rid, key_id)
        for path, auth, body in (
            ("/v1/responses", {"Authorization": f"Bearer {token}"}, {"input": marker, "store": False}),
            ("/v1/messages", {"x-api-key": token, "anthropic-version": "2023-06-01"},
             {"max_tokens": 40, "messages": [{"role": "user", "content": marker}]}),
        ):
            other = request(f"{WORKBENCH}{path}", "POST", {"model": PRIMARY, **body}, auth)
            expect(other.status == 200 and marker in other.body.decode(), f"{path} returned HTTP {other.status} or no answer")
        denied = chat(token, BACKUP, nonce())
        anonymous = chat(None, PRIMARY, nonce())
        expect(denied.status == 403 and denied.code == "forbidden", f"ungranted backup model returned HTTP {denied.status}, expected 403 forbidden")
        expect(anonymous.status == 401, f"chat without a key returned HTTP {anonymous.status}, expected 401")
        return {"request_id": rid, "model": PRIMARY, "ungranted_model": BACKUP, "allowed_status": response.status,
                "denied_status": denied.status, "anonymous_status": anonymous.status, "grants": grant_status}

    def settled(self) -> dict:
        expect(self.success is not None, "no successful scoped request to reconcile")
        rid, key_id = self.success
        row = request_rows(self.console, {rid: PRIMARY}, key_id)[rid]
        expect(row["outcome"] == "ok" and row["billing_state"] == "settled",
               f"Operations row {rid} did not show a settled success")
        detail = request_detail(self.console, rid)
        attempt = next((a for a in detail["attempts"] if a["id"] == rid), None)
        ledger = attempt["ledger"] if attempt else None
        cost = ledger["cost_micros"] if ledger else None
        expect(ledger is not None and ledger["state"] == "settled" and type(cost) is int and cost > 0,
               f"Operations detail {rid} did not show a positive settled cost")
        return {**row, "cost_micros": cost}

    def exhausted(self) -> dict:
        expect(self.success is not None and self.principal is not None, "no successful baseline for the limited key")
        key_id, token = self.mint(self.principal, monthly_budget_micros=0)
        response = chat(token, PRIMARY, nonce())
        expect(response.status == 429 and response.code == "allowance_exhausted",
               f"limited key returned HTTP {response.status}, expected 429 allowance_exhausted")
        expect(response.json["error"]["message"] == "The API key's monthly spend limit is used up.",
               "the allowance refusal did not come from the API key spend limit")
        rid = request_id(response)
        row = request_rows(self.console, {rid: PRIMARY}, key_id)[rid]
        expect(row["outcome"] == "allowance_exhausted" and row["billing_state"] is None,
               f"Operations row {rid} did not show an unbilled allowance refusal")
        return {**row, "status": 429, "monthly_budget_micros": 0}

    def failover(self, command: list[str], operator_id: str) -> dict:
        key_id, token = self.mint(operator_id)
        marker = nonce()
        before = chat(token, ROUTE, marker)
        check_answer(before, ROUTE, marker)
        expect(before.headers.get("x-kurokeep-model") == PRIMARY, "chat-demo did not start on the primary model")
        try:
            compose_call(command, "stop", "model")
            expect(not compose_call(command, "ps", "--status", "running", "--quiet", "model").strip(),
                   "primary model service is still running")
            marker = nonce()
            after = chat(token, ROUTE, marker)
            check_answer(after, ROUTE, marker)
            expect(after.headers.get("x-kurokeep-route") == ROUTE and after.headers.get("x-kurokeep-model") == BACKUP,
                   "chat-demo did not select the backup model")
            root = request_id(after)
        finally:
            compose_call(command, "start", "model")
            wait_http(f"{MODEL}/v1/dispatches", seconds=20)

        detail = request_detail(self.console, root)
        expect(detail["route_id"] == ROUTE and detail["attempt_history_available"] is True,
               "failover request detail did not show linked routing history")
        attempts = detail["attempts"]
        expect(len(attempts) == 2, "expected exactly two linked failover attempts")
        retry = next((a for a in attempts if a["parent_request_id"] == root), None)
        expect(retry is not None, "failover detail is missing the backup attempt linked to the root request ID")
        retry_id = str(UUID(retry["id"]))
        expect(retry_id != root, "failover attempt reused the root request ID")
        rows = request_rows(self.console, {root: PRIMARY, retry_id: BACKUP}, key_id)
        expect(rows[root]["outcome"] in {"upstream_failed", "unavailable", "overloaded"}
               and rows[root]["billing_state"] == "released_no_charge",
               "primary failover attempt did not fail without a charge")
        expect(rows[retry_id]["outcome"] == "ok" and rows[retry_id]["billing_state"] == "settled",
               "backup failover attempt did not settle successfully")
        return {"route": ROUTE, "selected_model": BACKUP, "model_restored": True,
                "primary": rows[root], "backup": rows[retry_id]}

    def cleanup(self) -> dict:
        failures = []
        revoked = 0
        for name, (principal, key_id) in self.keys.items():
            try:
                # Recover a committed mint even if its one-time response was lost.
                if key_id is None:
                    query = urlencode({"app_id": APP, "principal_id": principal, "limit": 200})
                    found = self.console.get(f"/admin/api-keys?{query}")
                    expect(found.status == 200, "could not locate the proof key for revocation")
                    key_id = next((str(UUID(k["id"])) for k in found.json["items"] if k["name"] == name), None)
                if key_id is not None:
                    result = self.console.post(f"/admin/api-keys/{key_id}/revoke")
                    expect(result.status == 200 and bool(result.json["revoked_at"]), "virtual API key was not revoked")
                    revoked += 1
            except Exception:
                failures.append(f"key {key_id or name}")
        for grant in reversed(self.grants):
            try:
                result = self.console.call("DELETE", "/admin/grants", grant)
                expect(result.status in (204, 404), "proof grant was not removed")
            except Exception:
                failures.append(f"{grant['type']} grant")
        expect(not failures, f"cleanup failed for {', '.join(failures)}")
        return {"keys_revoked": revoked, "grants_removed": len(self.grants)}


def safe(check, *args):
    """Only controlled failure messages enter the ledger."""
    try:
        return check(*args)
    except Fail:
        raise
    except Exception as exc:
        raise Fail(f"{type(exc).__name__} while running {check.__name__}") from None


def main() -> int:
    parser = argparse.ArgumentParser(prog="quickstart-proof.sh", description=__doc__)
    parser.add_argument("--project", default="kurokeep-quickstart", help="existing Docker Compose project")
    parser.add_argument("--expect-image", metavar="REF", help="required middleware image reference")
    parser.add_argument("--out", type=Path, default=MW / ".local/quickstart-proof.json", help="JSON evidence path")
    parser.add_argument("--skip-failover", action="store_true", help="skip the check that stops and restarts model")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]*", args.project):
        parser.error("invalid Compose project name")
    if args.expect_image is not None and not re.fullmatch(IMAGE_REF, args.expect_image):
        parser.error("invalid --expect-image reference")
    command = [DOCKER, "compose", "-f", str(MW / "deploy/compose.quickstart.yaml"), "-p", args.project]
    ledger = Ledger(args.out, meta={"project": args.project, "expected_image": args.expect_image,
                                   "failover_enabled": not args.skip_failover})
    ledger.save()
    services: dict = {}
    browser: dict = {}
    operator = None
    keys = None

    def require(*checks: str) -> None:
        blocked = set(checks) & ledger.failed
        expect(not blocked, f"requires passing checks {', '.join(sorted(blocked))}")

    def console_login() -> dict:
        nonlocal operator, keys
        require("services")
        operator = safe(signed_operator)
        keys = KeyProof(operator[0])
        return {"subject": OPERATOR, "is_operator": True}

    def assets() -> dict:
        require("services")
        return safe(workbench_assets)

    def browser_login() -> dict:
        require("console")
        return safe(browser_answer, operator[1], browser)

    def with_keys(check, *needs):
        require("console", *needs)
        return safe(check, keys)

    ledger.run("services", "Compose seeds, running services and images",
               lambda: safe(stack_services, command, args.expect_image, services), partial=lambda: {"services": services})
    ledger.run("console", "Console operator sign-in", console_login)
    ledger.run("workbench", "Workbench HTML and JavaScript assets", assets)
    ledger.run("browser", "Workbench browser sign-in and answered question", browser_login, partial=lambda: browser)
    try:
        ledger.run("api-key", "Scoped key chat and authentication refusals", lambda: with_keys(KeyProof.scoped_key))
        ledger.run("settled", "Successful chat and settled cost in Operations", lambda: with_keys(KeyProof.settled))
        ledger.run("allowance", "Key spend limit refusal in Operations", lambda: with_keys(KeyProof.exhausted))
        if not args.skip_failover:
            ledger.run("failover", "Chat route failover and both Operations attempts",
                       lambda: with_keys(lambda proof: proof.failover(command, operator[1]), "api-key", "settled", "allowance"))
    finally:
        if keys and (keys.keys or keys.grants):
            ledger.run("cleanup", "Revoke proof keys and remove proof grants", lambda: safe(keys.cleanup))
    return int(bool(ledger.failed))


def interrupted(_signal, _frame) -> None:
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupted)
    try:
        raise SystemExit(main())
    except KeyboardInterrupt:
        raise SystemExit(130) from None

"""Shared plumbing for the local end-to-end proof: the check ledger, an HTTP client that talks to
*.localhost origins through 127.0.0.1 (no DNS needed), sign-in through scripts/dev-login.sh, and
Compose helpers. Evidence never holds cookies, CSRF tokens, preview tokens or idempotency keys.
"""

from __future__ import annotations

import http.client
import json
import os
import shutil
import subprocess
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

MW = Path(__file__).resolve().parents[2]  # apps/middleware
STACK = Path(os.environ.get("E2E_STACK_DIR", MW))
# Absolute tool paths (ruff S607); each falls back to its bare name so a missing tool fails loudly.
DOCKER, NPM, NODE, GIT = (shutil.which(t) or t for t in ("docker", "npm", "node", "git"))
COMPOSE = [DOCKER, "compose", "-f", str(STACK / "deploy/compose.local.yaml")]
WORK = Path(os.environ.get("E2E_WORK", MW / ".local/e2e"))
CONSOLE = "http://console.localhost:8080"
PORTFOLIO = "http://portfolio.localhost:8080"
WORKBENCH = "http://workbench.localhost:8080"
FIXTURE = "http://fixture.localhost:8080"
PREVIEW = "http://preview.localhost:8080"
MODEL = "http://127.0.0.1:9091"


WORKAROUNDS: set[str] = set()
State = dict[str, Any]  # shared run state passed to every check


class Skip(Exception):
    """A dependency failed; the check is recorded as SKIPPED."""


class Fail(Exception):
    pass


def expect(cond: bool, message: str) -> None:
    if not cond:
        raise Fail(message)


@dataclass
class Ledger:
    path: Path
    checks: list[dict] = field(default_factory=list)
    meta: dict = field(default_factory=dict)
    failed: set[str] = field(default_factory=set)

    def run(
        self,
        cid: str,
        title: str,
        fn: Callable[[], dict | None],
        needs: tuple[str, ...] = (),
        partial: Callable[[], dict] | None = None,
    ) -> dict | None:
        """Run one check. `fn` returns a dict of evidence; Fail or any error marks FAIL, keeping
        whatever evidence `partial()` holds at that point."""
        start = time.time()
        rec: dict = {"id": cid, "title": title}
        blocked = [n for n in needs if n in self.failed]
        try:
            if blocked:
                raise Skip(f"depends on failed {', '.join(blocked)}")
            rec["evidence"] = fn() or {}
            rec["result"] = "PASS"
        except Skip as e:
            rec["result"], rec["cause"] = "SKIPPED", str(e)
            self.failed.add(cid)
        except Fail as e:
            rec["result"], rec["cause"] = "FAIL", str(e)
            self.failed.add(cid)
        except Exception as e:  # noqa: BLE001 - an unexpected error is a FAIL with its cause
            rec["result"], rec["cause"] = "FAIL", f"{type(e).__name__}: {e}"
            self.failed.add(cid)
        if "evidence" not in rec and partial and partial():
            rec["evidence"] = partial()
        rec["seconds"] = round(time.time() - start, 2)
        self.checks.append(rec)
        print(f"[{rec['result']:7}] {cid} {title}" + (f" -- {rec.get('cause')}" if "cause" in rec else ""), flush=True)
        self.save()
        return rec.get("evidence")

    def save(self) -> None:
        summary = {r: sum(1 for c in self.checks if c["result"] == r) for r in ("PASS", "FAIL", "SKIPPED")}
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.path.write_text(json.dumps({**self.meta, "summary": summary, "checks": self.checks}, indent=2) + "\n")


@dataclass
class Resp:
    status: int
    headers: dict[str, str]
    body: bytes

    @property
    def json(self) -> Any:
        try:
            return json.loads(self.body or b"null")
        except ValueError:
            return None

    @property
    def code(self) -> str:
        j = self.json
        return (j.get("error") or {}).get("code", "") if isinstance(j, dict) else ""

    def brief(self) -> dict:
        return {"status": self.status, **({"code": self.code} if self.code else {})}


def request(
    url: str,
    method: str = "GET",
    body: bytes | dict | list | None = None,
    headers: dict[str, str] | None = None,
    cookies: dict[str, str] | None = None,
    timeout: float = 60,
) -> Resp:
    """One request without following redirects. `url` names the origin host; the socket goes to 127.0.0.1."""
    u = urlsplit(url)
    conn = http.client.HTTPConnection("127.0.0.1", u.port or 80, timeout=timeout)
    h = {"Host": u.netloc, **(headers or {})}
    if cookies:
        h["Cookie"] = "; ".join(f"{k}={v}" for k, v in cookies.items())
    if isinstance(body, (dict, list)):
        body = json.dumps(body).encode()
        h.setdefault("content-type", "application/json")
    path = u.path + (f"?{u.query}" if u.query else "")
    try:
        conn.request(method, path or "/", body=body, headers=h)
        r = conn.getresponse()
        data = r.read()
        return Resp(r.status, {k.lower(): v for k, v in r.getheaders()}, data)
    finally:
        conn.close()


def parse_jar(path: Path) -> dict[str, str]:
    out = {}
    for line in path.read_text().splitlines():
        if line.startswith("#HttpOnly_"):
            line = line[len("#HttpOnly_") :]
        elif not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) == 7:
            out[parts[5]] = parts[6]
    return out


@dataclass
class Session:
    """A signed-in browser stand-in on one origin."""

    origin: str
    subject: str
    cookies: dict[str, str]
    csrf: str
    app_mode: bool

    @property
    def api(self) -> str:
        return f"{self.origin}{'/_mw/api/v1' if self.app_mode else '/api/v1'}"

    def call(
        self, method: str, path: str, body: bytes | dict | None = None, headers: dict[str, str] | None = None, **kw: Any
    ) -> Resp:
        """`path` is relative to this session's API base unless it starts with http."""
        url = path if path.startswith("http") else f"{self.api}{path}"
        h = dict(headers or {})
        if method != "GET":
            h.setdefault("x-csrf-token", self.csrf)
            h.setdefault("Origin", self.origin)
        return request(url, method, body, h, self.cookies, **kw)

    def get(self, path: str, **kw: Any) -> Resp:
        return self.call("GET", path, **kw)

    def post(self, path: str, body: bytes | dict | None = None, **kw: Any) -> Resp:
        return self.call("POST", path, body, **kw)


def sign_in(origin: str, subject: str, *, app: bool = False) -> Session:
    """Sign in through the fixture issuer with scripts/dev-login.sh (authorization code + PKCE)."""
    jar = WORK / f"jar-{urlsplit(origin).hostname}-{subject}.txt"
    args = [str(MW / "scripts/dev-login.sh"), origin, subject, str(jar)]
    if app:
        args.append("/_mw/auth/login")
    # The server limits sign-in requests per client (burst 10, 1/s); the proof signs in often from
    # one address, so a refused start waits for the bucket to refill. The local configs raise
    # limits.login_starts_burst for the same reason.
    for _ in range(6):
        p = subprocess.run(args, capture_output=True, text=True, timeout=60)  # noqa: S603 - fixed local script
        # The callback shares the per-client sign-in bucket, so it can be refused (503) too.
        if p.returncode == 0 or not any(m in p.stderr for m in ("did not redirect", "HTTP 503")):
            break
        time.sleep(3)
    if p.returncode != 0:
        raise Fail(f"dev-login.sh {origin} {subject} exited {p.returncode}: {p.stderr.strip()[:300]}")
    cookies = parse_jar(jar)
    jar.unlink(missing_ok=True)
    csrf = p.stdout.strip()
    # An app session learns its CSRF token from GET /_mw/api/v1/app, which needs user-app access:
    # a signed-in user without access has a session but no token (and nothing to call).
    expect(bool(cookies) and (bool(csrf) or app), f"sign-in on {origin} produced no session or CSRF token")
    return Session(origin, subject, cookies, csrf, app)


def compose(*args: str, check: bool = True, timeout: int = 600, profile: bool = False) -> str:
    cmd = COMPOSE + (["--profile", "e2e"] if profile else []) + list(args)
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)  # noqa: S603 - docker compose, fixed file
    if check and p.returncode != 0:
        raise Fail(f"{' '.join(args[:3])} exited {p.returncode}: {(p.stderr or p.stdout).strip()[-400:]}")
    return p.stdout


def psql(db: str, sql: str) -> str:
    """Superuser SQL in the postgres container (trust auth, local only). Returns unaligned rows."""
    return compose(
        "exec", "-T", "postgres", "psql", "-U", "postgres", "-d", db, "-At", "-v", "ON_ERROR_STOP=1", "-c", sql
    ).strip()


def wait_http(url: str, ok: tuple[int, ...] = (200,), seconds: int = 60) -> None:
    deadline = time.time() + seconds
    last = ""
    while time.time() < deadline:
        try:
            r = request(url, timeout=5)
            if r.status in ok:
                return
            last = str(r.status)
        except OSError as e:
            last = str(e)
        time.sleep(1)
    raise Fail(f"{url} not ready after {seconds}s ({last})")


def dispatches() -> dict:
    """The model fixture's per-request-hash arrival counts: the dispatch oracle."""
    return request(f"{MODEL}/v1/dispatches").json or {}


def log(msg: str) -> None:
    print(f"        {msg}", file=sys.stderr, flush=True)
